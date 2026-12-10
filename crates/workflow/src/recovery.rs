//! Requeues due workflow runs that have no pending advance job.
//!
//! Recovery is a [`RuntimeService`] in the [`RuntimeRole::Scheduler`] role.
//! Each pass claims due runs from the store with a lease (see
//! [`Store::claim_due`](crate::Store::claim_due)), so several recovery workers
//! can run concurrently without scheduling the same run twice, and enqueues a
//! zero-delay [`AdvanceJob`] for every claimed run.
//!
//! A run whose advance job cannot be enqueued stays claimed until its lease
//! expires and is retried on a later pass; the loop never aborts because of a
//! scheduling failure.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rume_foundation::runtime::{
    BoxFuture, RuntimeError, RuntimeHandle, RuntimeRole, RuntimeService, RuntimeStatus,
};
use tokio::sync::watch;

use crate::engine::Engine;
use crate::error::Error;
use crate::store::Store;
use crate::worker::{AdvanceJob, WorkflowScheduler};

/// Default lease held on a claimed run before it becomes claimable again.
pub const DEFAULT_RECOVERY_LEASE: Duration = Duration::from_secs(60);
/// Default maximum number of runs claimed per pass.
pub const DEFAULT_RECOVERY_LIMIT: usize = 100;
/// Default interval between recovery passes.
pub const DEFAULT_RECOVERY_INTERVAL: Duration = Duration::from_secs(30);

/// Outcome of one recovery pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Runs claimed from the store.
    pub claimed: usize,
    /// Advance jobs scheduled successfully.
    pub scheduled: usize,
    /// Advance jobs that failed to schedule; their runs are retried once the
    /// claim lease expires.
    pub failed: usize,
}

/// Requeues due runs that have no pending advance job.
pub struct WorkflowRecovery<S: Store> {
    engine: Arc<Engine<S>>,
    scheduler: Arc<dyn WorkflowScheduler>,
    lease: Duration,
    limit: usize,
    interval: Duration,
    status: watch::Sender<RuntimeStatus>,
}

impl<S: Store> WorkflowRecovery<S> {
    /// Creates recovery with the default lease, batch limit, and interval.
    pub fn new(engine: Arc<Engine<S>>, scheduler: Arc<dyn WorkflowScheduler>) -> Self {
        Self {
            engine,
            scheduler,
            lease: DEFAULT_RECOVERY_LEASE,
            limit: DEFAULT_RECOVERY_LIMIT,
            interval: DEFAULT_RECOVERY_INTERVAL,
            status: {
                let (status, _) = watch::channel(RuntimeStatus::Running);
                status
            },
        }
    }

    /// Sets how long a claimed run is held before it may be claimed again.
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    /// Sets the maximum number of runs claimed per pass.
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Sets the interval between passes of the supervised loop.
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Runs one recovery pass at `now`.
    ///
    /// Scheduler failures are counted in the report instead of aborting the
    /// pass, so one unavailable queue does not hide the remaining runs.
    pub async fn run_once(&self, now: DateTime<Utc>) -> Result<RecoveryReport, Error> {
        let due = self
            .engine
            .store()
            .claim_due(now, self.lease, self.limit)
            .await
            .map_err(|err| Error::Store(err.to_string()))?;

        let mut report = RecoveryReport {
            claimed: due.len(),
            ..RecoveryReport::default()
        };

        for run in due {
            let mut job = AdvanceJob::new(run.id.clone(), run.name.clone());
            if let Some(tenant) = &run.tenant_id {
                job = job.with_tenant(tenant.clone());
            }
            match self.scheduler.schedule(job, Duration::ZERO).await {
                Ok(()) => report.scheduled += 1,
                Err(message) => {
                    tracing::warn!(
                        error = %message,
                        run_id = %run.id,
                        "failed to schedule recovered advance job"
                    );
                    report.failed += 1;
                }
            }
        }

        Ok(report)
    }

    /// Supervised interval loop; exits when `shutdown` flips or its sender drops.
    async fn run_loop(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }

            let next_status = match self.run_once(rume_foundation::time::now()).await {
                Ok(report) if report.failed > 0 => RuntimeStatus::Failed(format!(
                    "{} recovered advance job(s) could not be scheduled",
                    report.failed
                )),
                Ok(_) => RuntimeStatus::Running,
                Err(_) => RuntimeStatus::Failed("workflow recovery pass failed".to_string()),
            };
            self.status.send_replace(next_status);

            tokio::select! {
                biased;
                _ = shutdown.wait_for(|stopped| *stopped) => break,
                _ = tokio::time::sleep(self.interval) => {}
            }
        }

        self.status.send_replace(RuntimeStatus::Stopped);
    }
}

impl<S: Store> Clone for WorkflowRecovery<S> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            scheduler: Arc::clone(&self.scheduler),
            lease: self.lease,
            limit: self.limit,
            interval: self.interval,
            status: self.status.clone(),
        }
    }
}

impl<S: Store> fmt::Debug for WorkflowRecovery<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkflowRecovery")
            .field("lease", &self.lease)
            .field("limit", &self.limit)
            .field("interval", &self.interval)
            .field("status", &self.status())
            .finish()
    }
}

impl<S: Store> RuntimeService for WorkflowRecovery<S> {
    fn name(&self) -> &'static str {
        "workflow-recovery"
    }

    fn role(&self) -> RuntimeRole {
        RuntimeRole::Scheduler
    }

    fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
        let recovery = self.clone();
        Box::pin(async move {
            recovery.status.send_replace(RuntimeStatus::Running);
            let status_rx = recovery.status.subscribe();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let guard = rume_foundation::runtime::RuntimeTaskGuard::new(
                recovery.status.clone(),
                shutdown_rx.clone(),
            );
            // Why: `CURRENT_CLOCK` is task-local and is not inherited across
            // `tokio::spawn`; re-install the clock captured in the caller's task
            // so a scoped `TestClock` still drives the recovery loop.
            let clock = rume_foundation::time::try_clock();
            let join = tokio::spawn(async move {
                let _guard = guard;
                if let Some(clock) = clock {
                    rume_foundation::time::scope(clock, recovery.run_loop(shutdown_rx)).await;
                } else {
                    recovery.run_loop(shutdown_rx).await;
                }
            });

            Ok(RuntimeHandle::monitored(
                "workflow-recovery",
                move |timeout| {
                    Box::pin(async move {
                        let _ = shutdown_tx.send(true);
                        let mut join = join;
                        match tokio::time::timeout(timeout, &mut join).await {
                            Ok(Ok(())) => true,
                            Ok(Err(_)) => false,
                            Err(_) => {
                                join.abort();
                                let _ = join.await;
                                false
                            }
                        }
                    })
                },
                status_rx,
            ))
        })
    }

    fn status(&self) -> RuntimeStatus {
        self.status.borrow().clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::TimeZone;
    use tokio::sync::Notify;

    use super::*;
    use crate::store::{Commit, InMemoryStore, NewRun, RunId, RunStatus};

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().expect("instant")
    }

    #[derive(Debug, Default)]
    struct RecordingScheduler {
        scheduled: Mutex<Vec<(AdvanceJob, Duration)>>,
        remaining_failures: AtomicUsize,
        called: Notify,
    }

    impl RecordingScheduler {
        fn failing(times: usize) -> Self {
            Self {
                remaining_failures: AtomicUsize::new(times),
                ..Self::default()
            }
        }

        fn jobs(&self) -> Vec<(AdvanceJob, Duration)> {
            self.scheduled.lock().unwrap().clone()
        }

        fn len(&self) -> usize {
            self.scheduled.lock().unwrap().len()
        }
    }

    impl WorkflowScheduler for RecordingScheduler {
        fn schedule(&self, job: AdvanceJob, delay: Duration) -> BoxFuture<'_, Result<(), String>> {
            // Why: a compare-exchange loop instead of `fetch_update`, which
            // newer compilers deprecate but the MSRV toolchain still requires.
            let mut current = self.remaining_failures.load(Ordering::SeqCst);
            let fails = loop {
                if current == 0 {
                    break false;
                }
                match self.remaining_failures.compare_exchange(
                    current,
                    current - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break true,
                    Err(actual) => current = actual,
                }
            };
            if !fails {
                self.scheduled.lock().unwrap().push((job, delay));
            }
            self.called.notify_one();
            Box::pin(async move {
                if fails {
                    Err("queue unavailable".to_string())
                } else {
                    Ok(())
                }
            })
        }
    }

    async fn seed(
        store: &InMemoryStore,
        id: &str,
        status: RunStatus,
        wake_at: Option<i64>,
        created: i64,
    ) {
        store
            .create(NewRun {
                id: RunId::from(id),
                name: "wf".to_string(),
                input: b"{}".to_vec(),
                created_at: at(created),
            })
            .await
            .expect("create");
        store
            .commit(
                &RunId::from(id),
                Commit {
                    entries: Vec::new(),
                    status,
                    wake_at: wake_at.map(at),
                    output: None,
                    error: None,
                    lease_token: None,
                    updated_at: at(created),
                },
            )
            .await
            .expect("commit");
    }

    async fn seed_tenant(
        store: &InMemoryStore,
        id: &str,
        tenant: &str,
        wake_at: i64,
        created: i64,
    ) {
        store
            .create_for_tenant(
                NewRun {
                    id: RunId::from(id),
                    name: "wf".to_string(),
                    input: b"{}".to_vec(),
                    created_at: at(created),
                },
                tenant,
            )
            .await
            .expect("create");
        store
            .commit_for_tenant(
                &RunId::from(id),
                tenant,
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Sleeping,
                    wake_at: Some(at(wake_at)),
                    output: None,
                    error: None,
                    lease_token: None,
                    updated_at: at(created),
                },
            )
            .await
            .expect("commit");
    }

    fn recovery(
        store: InMemoryStore,
        scheduler: &Arc<RecordingScheduler>,
    ) -> WorkflowRecovery<InMemoryStore> {
        let cloned = Arc::clone(scheduler);
        let scheduler: Arc<dyn WorkflowScheduler> = cloned;
        WorkflowRecovery::new(Arc::new(Engine::new(store)), scheduler)
    }

    #[tokio::test]
    async fn due_run_is_claimed_once_within_the_lease() {
        let store = InMemoryStore::new();
        seed(&store, "run-1", RunStatus::Sleeping, Some(100), 10).await;
        let scheduler = Arc::new(RecordingScheduler::default());
        let recovery = recovery(store, &scheduler).with_lease(Duration::from_secs(30));

        let first = recovery.run_once(at(200)).await.expect("pass");
        assert_eq!(
            first,
            RecoveryReport {
                claimed: 1,
                scheduled: 1,
                failed: 0,
            }
        );
        assert_eq!(
            scheduler.jobs(),
            vec![(AdvanceJob::new(RunId::from("run-1"), "wf"), Duration::ZERO)]
        );

        let second = recovery.run_once(at(210)).await.expect("pass");
        assert_eq!(second, RecoveryReport::default());
        assert_eq!(scheduler.len(), 1);
    }

    #[tokio::test]
    async fn tenant_run_is_claimed_and_scheduled_with_its_tenant() {
        let store = InMemoryStore::new();
        seed_tenant(&store, "run-1", "acme", 100, 10).await;
        let scheduler = Arc::new(RecordingScheduler::default());
        let recovery = recovery(store, &scheduler).with_lease(Duration::from_secs(30));

        let report = recovery.run_once(at(200)).await.expect("pass");
        assert_eq!(report.claimed, 1);
        assert_eq!(report.scheduled, 1);
        assert_eq!(
            scheduler.jobs()[0].0.tenant.as_deref(),
            Some("acme"),
            "recovery must hand the owning tenant to the advance job"
        );
    }

    #[tokio::test]
    async fn run_becomes_claimable_again_after_the_lease() {
        let store = InMemoryStore::new();
        seed(&store, "run-1", RunStatus::Sleeping, Some(100), 10).await;
        let scheduler = Arc::new(RecordingScheduler::default());
        let recovery = recovery(store, &scheduler).with_lease(Duration::from_secs(30));

        recovery.run_once(at(200)).await.expect("pass");
        assert_eq!(scheduler.len(), 1);

        recovery.run_once(at(229)).await.expect("pass");
        assert_eq!(scheduler.len(), 1);

        let after_lease = recovery.run_once(at(230)).await.expect("pass");
        assert_eq!(after_lease.claimed, 1);
        assert_eq!(after_lease.scheduled, 1);
        assert_eq!(scheduler.len(), 2);
    }

    #[tokio::test]
    async fn ignores_not_due_completed_and_waiting_without_wake() {
        let store = InMemoryStore::new();
        seed(&store, "not-due", RunStatus::Sleeping, Some(500), 10).await;
        seed(&store, "completed", RunStatus::Completed, Some(100), 20).await;
        seed(&store, "waiting", RunStatus::Waiting, None, 30).await;
        seed(&store, "pending-wake", RunStatus::Pending, Some(150), 50).await;
        let scheduler = Arc::new(RecordingScheduler::default());
        let recovery = recovery(store, &scheduler).with_lease(Duration::from_secs(3_600));

        let report = recovery.run_once(at(200)).await.expect("pass");
        assert_eq!(report.claimed, 1);
        assert_eq!(scheduler.jobs()[0].0.run_id, RunId::from("pending-wake"));

        let report = recovery.run_once(at(500)).await.expect("pass");
        assert_eq!(report.claimed, 1);
        assert_eq!(scheduler.jobs()[1].0.run_id, RunId::from("not-due"));

        let report = recovery.run_once(at(1_000)).await.expect("pass");
        assert_eq!(report, RecoveryReport::default());
    }

    #[tokio::test]
    async fn scheduler_failure_is_reported_and_retried_after_the_lease() {
        let store = InMemoryStore::new();
        seed(&store, "run-1", RunStatus::Sleeping, Some(100), 10).await;
        let scheduler = Arc::new(RecordingScheduler::failing(1));
        let recovery = recovery(store, &scheduler).with_lease(Duration::from_secs(30));

        let failed = recovery.run_once(at(200)).await.expect("pass");
        assert_eq!(
            failed,
            RecoveryReport {
                claimed: 1,
                scheduled: 0,
                failed: 1,
            }
        );
        assert!(scheduler.jobs().is_empty());

        let held = recovery.run_once(at(210)).await.expect("pass");
        assert_eq!(held, RecoveryReport::default());

        let retried = recovery.run_once(at(230)).await.expect("pass");
        assert_eq!(
            retried,
            RecoveryReport {
                claimed: 1,
                scheduled: 1,
                failed: 0,
            }
        );
        assert_eq!(scheduler.len(), 1);
    }

    #[tokio::test]
    async fn runtime_service_starts_and_drains_the_loop() {
        let store = InMemoryStore::new();
        seed(&store, "run-1", RunStatus::Sleeping, Some(100), 10).await;
        let scheduler = Arc::new(RecordingScheduler::default());
        let recovery = recovery(store, &scheduler)
            .with_interval(Duration::from_secs(60))
            .with_lease(Duration::from_secs(3_600));

        assert_eq!(RuntimeService::name(&recovery), "workflow-recovery");
        assert_eq!(recovery.role(), RuntimeRole::Scheduler);

        let handle = recovery.start().await.expect("start");
        scheduler.called.notified().await;
        assert_eq!(scheduler.len(), 1);
        assert_eq!(recovery.status(), RuntimeStatus::Running);

        assert!(handle.shutdown(Duration::from_secs(5)).await);
        assert_eq!(recovery.status(), RuntimeStatus::Stopped);
    }
}
