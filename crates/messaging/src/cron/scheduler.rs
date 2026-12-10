//! Leader-elected distributed cron scheduler implementation.

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::FutureExt;
use rume_data::coordination::LeaderElector;
use rume_data::coordination::heartbeat::run_cancellable;
use rume_foundation::time::{Clock, MonotonicInstant, monotonic_now};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, error, warn};

use crate::cron::spec::{CronError, CronJobSpec};
use crate::jobs::{Job, JobQueue, RetryPolicy};

/// Pinned boxed future type alias for cron job callbacks.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type CronHandler =
    Arc<dyn Fn(DateTime<Utc>) -> BoxFuture<'static, Result<(), CronError>> + Send + Sync>;

/// Wrapper attaching a deterministic `cron:{job_name}:{unix_ts}` idempotency key to a typed
/// [`Job`] without altering its serialized payload or metadata.
struct CronIdempotentJob<J> {
    inner: J,
    idempotency_key: String,
}

impl<J: Serialize> Serialize for CronIdempotentJob<J> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.inner.serialize(serializer)
    }
}

impl<'de, J: Deserialize<'de>> Deserialize<'de> for CronIdempotentJob<J> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        J::deserialize(deserializer).map(|inner| Self {
            inner,
            idempotency_key: String::new(),
        })
    }
}

impl<J: Job> Job for CronIdempotentJob<J> {
    const NAME: &'static str = J::NAME;

    fn retry_policy(&self) -> RetryPolicy {
        self.inner.retry_policy()
    }

    fn timeout(&self) -> Option<Duration> {
        self.inner.timeout()
    }

    fn idempotency_key(&self) -> Option<String> {
        Some(self.idempotency_key.clone())
    }

    fn tenant_id(&self) -> Option<String> {
        self.inner.tenant_id()
    }

    fn trace_context(&self) -> Option<String> {
        self.inner.trace_context()
    }

    fn queue(&self) -> &str {
        self.inner.queue()
    }

    fn priority(&self) -> i32 {
        self.inner.priority()
    }
}

#[derive(Clone)]
struct RegisteredCronJob {
    spec: CronJobSpec,
    handler: CronHandler,
}

/// Durable per-job last-run watermark used to survive leader failover.
///
/// Without it, a new leader recomputes the schedule from "now" and can silently drop a tick
/// that became due exactly while leadership moved (notably under
/// [`MissedTickPolicy::RunOnce`](crate::cron::MissedTickPolicy::RunOnce)).
pub trait CronWatermarkStore: Debug + Send + Sync + 'static {
    /// Loads the last successfully executed `scheduled_at` for `job`, if any.
    fn load(&self, job: &str) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, CronError>>;

    /// Persists the last successfully executed `scheduled_at` for `job`.
    fn save(&self, job: &str, scheduled_at: DateTime<Utc>) -> BoxFuture<'_, Result<(), CronError>>;
}

/// Leader-elected cron scheduler ensuring each recurring job runs once per cluster.
#[derive(Clone)]
pub struct CronScheduler {
    elector: Arc<dyn LeaderElector>,
    role: String,
    candidate_id: String,
    lease_ttl: Duration,
    jobs: Vec<RegisteredCronJob>,
    watermark_store: Option<Arc<dyn CronWatermarkStore>>,
}

impl Debug for CronScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CronScheduler")
            .field("role", &self.role)
            .field("candidate_id", &self.candidate_id)
            .field("lease_ttl", &self.lease_ttl)
            .field("job_count", &self.jobs.len())
            .finish_non_exhaustive()
    }
}

impl CronScheduler {
    /// Creates a new leader-elected cron scheduler.
    pub fn new(
        elector: Arc<dyn LeaderElector>,
        role: impl Into<String>,
        candidate_id: impl Into<String>,
        lease_ttl: Duration,
    ) -> Self {
        Self {
            elector,
            role: role.into(),
            candidate_id: candidate_id.into(),
            lease_ttl,
            jobs: Vec::new(),
            watermark_store: None,
        }
    }

    /// Attaches a durable last-run watermark store.
    pub fn with_watermark_store(mut self, store: Arc<dyn CronWatermarkStore>) -> Self {
        self.watermark_store = Some(store);
        self
    }

    /// Registers a recurring cron job with an async handler closure.
    pub fn register<F, Fut>(&mut self, spec: CronJobSpec, handler: F) -> Result<(), CronError>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CronError>> + Send + 'static,
    {
        self.register_with_scheduled(spec, move |_scheduled_at| handler())
    }

    fn register_with_scheduled<F, Fut>(
        &mut self,
        spec: CronJobSpec,
        handler: F,
    ) -> Result<(), CronError>
    where
        F: Fn(DateTime<Utc>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), CronError>> + Send + 'static,
    {
        if self.jobs.iter().any(|job| job.spec.name == spec.name) {
            return Err(CronError::Execution(format!(
                "duplicate cron job name '{}'",
                spec.name
            )));
        }

        let handler: CronHandler = Arc::new(move |scheduled_at| Box::pin(handler(scheduled_at)));
        self.jobs.push(RegisteredCronJob { spec, handler });
        Ok(())
    }

    /// Registers a recurring cron job that enqueues a [`Job`] onto a [`JobQueue`] with a
    /// deterministic `cron:{job_name}:{unix_ts}` idempotency key so failover within the same
    /// tick cannot double-execute.
    pub fn register_job<Q, J, F>(
        &mut self,
        spec: CronJobSpec,
        queue: Arc<Q>,
        job_factory: F,
    ) -> Result<(), CronError>
    where
        Q: JobQueue + 'static,
        J: Job,
        F: Fn() -> J + Send + Sync + 'static,
    {
        let job_name = spec.name.clone();
        let factory = Arc::new(job_factory);
        self.register_with_scheduled(spec, move |scheduled_at| {
            let queue = Arc::clone(&queue);
            let idempotency_key = format!("cron:{job_name}:{}", scheduled_at.timestamp());
            let wrapped = CronIdempotentJob {
                inner: factory(),
                idempotency_key,
            };
            async move {
                queue
                    .enqueue(wrapped)
                    .await
                    .map(|_| ())
                    .map_err(|err| CronError::Execution(err.to_string()))
            }
        })
    }

    /// Starts the leader-election loop and cron scheduling tasks.
    pub fn start(self) -> CronSchedulerHandle {
        self.start_guarded(None)
    }

    /// Starts the loops, optionally reporting their fate into `status`.
    ///
    /// A task that panics or exits before shutdown publishes
    /// [`RuntimeStatus::Failed`]; a requested shutdown publishes `Stopped`.
    fn start_guarded(
        self,
        status: Option<watch::Sender<rume_foundation::runtime::RuntimeStatus>>,
    ) -> CronSchedulerHandle {
        let (job_shutdown_tx, job_shutdown_rx) = watch::channel(false);
        let (election_shutdown_tx, mut election_shutdown_rx) = watch::channel(false);
        let (leader_tx, leader_rx) = watch::channel::<Option<MonotonicInstant>>(None);
        let mut job_tasks = JoinSet::new();
        // Why: `CURRENT_CLOCK` is a task-local, so it is not inherited by the spawned
        // election/job loops. Capture it here (in the caller's task) and re-install it
        // inside each spawned task below.
        let clock = rume_foundation::time::try_clock();

        let elector = self.elector;
        let role = self.role;
        let candidate_id = self.candidate_id;
        let lease_ttl = self.lease_ttl;

        let election_guard = status.as_ref().map(|status| {
            rume_foundation::runtime::RuntimeTaskGuard::new(
                status.clone(),
                election_shutdown_rx.clone(),
            )
        });
        let election_clock = clock.clone();
        let election_task = tokio::spawn(async move {
            let _guard = election_guard;
            with_clock(
                election_clock,
                run_election_loop(
                    elector,
                    role,
                    candidate_id,
                    lease_ttl,
                    leader_tx,
                    &mut election_shutdown_rx,
                ),
            )
            .await;
        });

        let watermark_store = self.watermark_store;
        for job in self.jobs {
            let mut job_shutdown = job_shutdown_rx.clone();
            let mut job_leader = leader_rx.clone();
            let job_watermarks = watermark_store.clone();
            let job_guard = status.as_ref().map(|status| {
                rume_foundation::runtime::RuntimeTaskGuard::new(
                    status.clone(),
                    job_shutdown.clone(),
                )
            });
            let job_clock = clock.clone();
            job_tasks.spawn(async move {
                let _guard = job_guard;
                with_clock(
                    job_clock,
                    run_job_loop(job, &mut job_leader, &mut job_shutdown, job_watermarks),
                )
                .await;
            });
        }

        CronSchedulerHandle {
            job_shutdown_tx,
            election_shutdown_tx,
            job_tasks,
            election_task,
        }
    }
}

/// Runs `future` with `clock` installed as the task-local clock, if one was captured.
///
/// Why: `CURRENT_CLOCK` is task-local and is not inherited across `tokio::spawn`, so each
/// spawned loop re-installs the clock captured by [`CronScheduler::start_guarded`] instead of
/// silently falling back to the system clock.
async fn with_clock<F>(clock: Option<Arc<dyn Clock>>, future: F) -> F::Output
where
    F: Future,
{
    match clock {
        Some(clock) => rume_foundation::time::scope(clock, future).await,
        None => future.await,
    }
}

fn is_leader_valid(leader_rx: &watch::Receiver<Option<MonotonicInstant>>) -> bool {
    leader_rx
        .borrow()
        .is_some_and(|deadline| monotonic_now() < deadline)
}

async fn run_election_loop(
    elector: Arc<dyn LeaderElector>,
    role: String,
    candidate_id: String,
    lease_ttl: Duration,
    leader_tx: watch::Sender<Option<MonotonicInstant>>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    // Why: renew at 1/3 of lease TTL (minimum 10ms) so transient jitter does not expire
    // leadership before the next renewal, while short test TTLs still fail over quickly.
    let renew_interval = (lease_ttl / 3).max(Duration::from_millis(10));
    // Why: the local lease deadline is a time reading, so it uses the injectable
    // monotonic clock. The waits themselves stay on `tokio::time`.
    let mut leader_deadline: Option<MonotonicInstant> = None;
    let mut leader_term: u64 = 0;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if let Some(deadline) = leader_deadline {
            let remaining = deadline.saturating_duration_since(monotonic_now());
            if remaining.is_zero() {
                warn!(role = %role, candidate_id = %candidate_id, "cron leadership lease expired locally");
                leader_deadline = None;
                let _ = leader_tx.send(None);
                continue;
            }
            // Why: bound `elector.renew` by the remaining local lease TTL so a hung
            // coordinator/network call cannot keep `leader_tx` armed past lease expiry
            // and cause split-brain double-firing. Measure `call_start` before the RPC so
            // network latency never inflates our local belief beyond server expiry.
            let call_start = monotonic_now();
            let renew_res = tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = tokio::time::timeout(remaining, elector.renew(&role, &candidate_id, leader_term, lease_ttl)) => res,
            };
            match renew_res {
                Ok(Ok(Some(lease))) => {
                    leader_term = lease.term;
                    let next_deadline = call_start + lease_ttl;
                    leader_deadline = Some(next_deadline);
                    let _ = leader_tx.send(leader_deadline);
                }
                Ok(Ok(None)) => {
                    warn!(role = %role, candidate_id = %candidate_id, "lost cron leadership lease");
                    leader_term = 0;
                    leader_deadline = None;
                    let _ = leader_tx.send(None);
                }
                Ok(Err(err)) => {
                    warn!(role = %role, candidate_id = %candidate_id, error = %err, "cron leadership renewal failed");
                    leader_deadline = None;
                    let _ = leader_tx.send(None);
                }
                Err(_) => {
                    warn!(role = %role, candidate_id = %candidate_id, "cron leadership renewal timed out; stepping down");
                    leader_deadline = None;
                    let _ = leader_tx.send(None);
                }
            }
        } else {
            let call_start = monotonic_now();
            let acquire_res = tokio::select! {
                biased;
                res = shutdown_rx.changed() => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = tokio::time::timeout(lease_ttl, elector.try_acquire(&role, &candidate_id, lease_ttl)) => res,
            };
            match acquire_res {
                Ok(Ok(Some(lease))) => {
                    leader_term = lease.term;
                    debug!(role = %role, candidate_id = %candidate_id, "acquired cron leadership");
                    let next_deadline = call_start + lease_ttl;
                    leader_deadline = Some(next_deadline);
                    let _ = leader_tx.send(leader_deadline);
                }
                Ok(Ok(None)) => {}
                Ok(Err(err)) => {
                    warn!(role = %role, candidate_id = %candidate_id, error = %err, "cron leadership acquisition failed");
                }
                Err(_) => {
                    warn!(role = %role, candidate_id = %candidate_id, "cron leadership acquisition timed out");
                }
            }
        }

        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(renew_interval) => {}
        }
    }

    let _ = leader_tx.send(None);
    if leader_deadline.is_some()
        && let Ok(Err(err)) =
            tokio::time::timeout(lease_ttl, elector.resign(&role, &candidate_id, leader_term)).await
    {
        warn!(role = %role, candidate_id = %candidate_id, error = %err, "failed to resign cron leadership on shutdown");
    }
}

async fn run_job_loop(
    job: RegisteredCronJob,
    leader_rx: &mut watch::Receiver<Option<MonotonicInstant>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    watermark_store: Option<Arc<dyn CronWatermarkStore>>,
) {
    let mut next_scheduled = match job.spec.next_tick(rume_foundation::time::now()) {
        Ok(next) => next,
        Err(err) => {
            error!(job = %job.spec.name, error = %err, "failed to compute initial cron tick");
            return;
        }
    };
    let mut was_leader = is_leader_valid(leader_rx);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        if !is_leader_valid(leader_rx) {
            was_leader = false;
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = leader_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
            continue;
        }

        // Why: on non-leader -> leader transition, recompute `next_scheduled` from `now`
        // so a long-running standby never fires stale missed ticks from before it became
        // leader (which the previous leader already executed).
        if !was_leader {
            // Why: resume from the durable watermark when one is configured, so a tick that
            // became due during failover is evaluated (and either run once or skipped by
            // policy) instead of being silently dropped by recomputing from `now`.
            let base = match &watermark_store {
                Some(store) => match store.load(&job.spec.name).await {
                    Ok(Some(last)) => last,
                    Ok(None) => rume_foundation::time::now(),
                    Err(err) => {
                        warn!(job = %job.spec.name, error = %err, "failed to load cron watermark; resuming from now");
                        rume_foundation::time::now()
                    }
                },
                None => rume_foundation::time::now(),
            };
            match job.spec.next_tick(base) {
                Ok(next) => next_scheduled = next,
                Err(err) => {
                    error!(job = %job.spec.name, error = %err, "failed to recompute cron tick on leadership acquisition");
                    break;
                }
            }
            was_leader = true;
        }

        let now = rume_foundation::time::now();
        if now < next_scheduled {
            let wait = (next_scheduled - now).to_std().unwrap_or(Duration::ZERO);
            let remaining_lease = leader_rx
                .borrow()
                .map(|d| d.saturating_duration_since(monotonic_now()))
                .unwrap_or(Duration::ZERO);
            if remaining_lease.is_zero() {
                was_leader = false;
                continue;
            }
            let sleep_dur = wait.min(remaining_lease);
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = leader_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    continue;
                }
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }

        if *shutdown_rx.borrow() || !is_leader_valid(leader_rx) {
            if !is_leader_valid(leader_rx) {
                was_leader = false;
            }
            continue;
        }

        let eval_now = rume_foundation::time::now();
        if eval_now < next_scheduled {
            continue;
        }
        let scheduled_at = next_scheduled;
        match job.spec.evaluate_tick(scheduled_at, eval_now) {
            Ok(decision) => {
                next_scheduled = decision.next_scheduled;
                if decision.should_run && is_leader_valid(leader_rx) && !*shutdown_rx.borrow() {
                    // Why: isolate panics in BOTH synchronous handler invocation and async
                    // future polling so a buggy cron handler cannot silently kill its
                    // scheduler task for all subsequent ticks (`RC-21`).
                    let fut_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (job.handler)(scheduled_at)
                    }));
                    match fut_res {
                        Ok(fut) => {
                            let guarded = std::panic::AssertUnwindSafe(fut).catch_unwind();
                            let (lost_tx, lost_rx) = watch::channel(false);
                            let mut leader_watch = leader_rx.clone();
                            let monitor = async move {
                                while is_leader_valid(&leader_watch) {
                                    if leader_watch.changed().await.is_err() {
                                        break;
                                    }
                                }
                                let _ = lost_tx.send(true);
                            };
                            tokio::pin!(monitor);
                            match tokio::select! {
                                res = run_cancellable(guarded, Some(&lost_rx)) => res,
                                _ = &mut monitor => None,
                            } {
                                Some(Ok(Ok(()))) => {
                                    if let Some(store) = &watermark_store
                                        && let Err(err) =
                                            store.save(&job.spec.name, scheduled_at).await
                                    {
                                        warn!(job = %job.spec.name, error = %err, "failed to persist cron watermark");
                                    }
                                }
                                Some(Ok(Err(err))) => {
                                    error!(job = %job.spec.name, error = %err, "cron job handler failed");
                                }
                                Some(Err(_)) => {
                                    error!(job = %job.spec.name, "cron job handler panicked during execution");
                                }
                                None => {
                                    warn!(job = %job.spec.name, "cron job handler cancelled after leadership loss");
                                }
                            }
                        }
                        Err(_) => {
                            error!(job = %job.spec.name, "cron job handler panicked during invocation");
                        }
                    }
                }
            }
            Err(err) => {
                error!(job = %job.spec.name, error = %err, "failed to evaluate cron tick");
                break;
            }
        }
    }
}

/// Handle for gracefully shutting down a running [`CronScheduler`].
#[derive(Debug)]
pub struct CronSchedulerHandle {
    job_shutdown_tx: watch::Sender<bool>,
    election_shutdown_tx: watch::Sender<bool>,
    job_tasks: JoinSet<()>,
    election_task: tokio::task::JoinHandle<()>,
}

impl CronSchedulerHandle {
    /// Signals shutdown, drains in-flight job handlers while keeping leadership renewal active,
    /// and only then resigns leadership — all bounded by `timeout` (`RC-10`).
    pub async fn shutdown(mut self, timeout: Duration) -> Result<(), CronError> {
        // Why: measure elapsed time on the injectable monotonic clock so the remaining
        // budget stays consistent with the clock used by the scheduler loops.
        let started = monotonic_now();
        let elapsed = || monotonic_now().saturating_duration_since(started);
        let deadline = tokio::time::Instant::now() + timeout.saturating_sub(elapsed());

        // Why: stop scheduling new job ticks first while keeping `election_task` renewing
        // the lease so another node cannot acquire leadership and double-fire a cron job
        // while an in-flight handler is still draining (`RC-10`).
        let _ = self.job_shutdown_tx.send(true);
        let drain_jobs = async {
            while let Some(res) = self.job_tasks.join_next().await {
                if let Err(err) = res
                    && !err.is_cancelled()
                {
                    warn!(error = %err, "cron background task panicked during shutdown");
                }
            }
        };

        let jobs_timed_out = tokio::time::timeout_at(deadline, drain_jobs).await.is_err();
        if jobs_timed_out {
            self.job_tasks.abort_all();
        }

        // Now resign leadership and wait for the election loop to finish within remaining budget.
        let _ = self.election_shutdown_tx.send(true);
        let remaining = timeout.saturating_sub(elapsed());
        if remaining.is_zero() {
            self.election_task.abort();
            return Err(CronError::Execution(
                "cron scheduler shutdown timed out".to_string(),
            ));
        }

        match tokio::time::timeout(remaining, &mut self.election_task).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) if !err.is_cancelled() => {
                warn!(error = %err, "cron election task panicked during shutdown");
            }
            Ok(Err(_)) => {}
            Err(_) => {
                self.election_task.abort();
                return Err(CronError::Execution(
                    "cron scheduler shutdown timed out".to_string(),
                ));
            }
        }

        if jobs_timed_out {
            return Err(CronError::Execution(
                "cron scheduler shutdown timed out".to_string(),
            ));
        }

        Ok(())
    }
}

impl Drop for CronSchedulerHandle {
    fn drop(&mut self) {
        let _ = self.job_shutdown_tx.send(true);
        let _ = self.election_shutdown_tx.send(true);
        self.job_tasks.abort_all();
        self.election_task.abort();
    }
}

impl rume_foundation::runtime::RuntimeService for CronScheduler {
    fn name(&self) -> &'static str {
        "cron"
    }

    fn role(&self) -> rume_foundation::runtime::RuntimeRole {
        rume_foundation::runtime::RuntimeRole::Scheduler
    }

    fn start(
        &self,
    ) -> rume_foundation::runtime::BoxFuture<
        '_,
        Result<rume_foundation::runtime::RuntimeHandle, rume_foundation::runtime::RuntimeError>,
    > {
        // Why: `CronScheduler::start` consumes the scheduler, so the supervised
        // service starts a clone and hands its shutdown handle to the runtime.
        let scheduler = self.clone();
        Box::pin(async move {
            let (status_tx, status_rx) =
                tokio::sync::watch::channel(rume_foundation::runtime::RuntimeStatus::Running);
            let handle = scheduler.start_guarded(Some(status_tx.clone()));
            Ok(rume_foundation::runtime::RuntimeHandle::monitored(
                "cron",
                move |timeout| {
                    Box::pin(async move {
                        let drained = handle.shutdown(timeout).await.is_ok();
                        status_tx.send_replace(rume_foundation::runtime::RuntimeStatus::Stopped);
                        drained
                    })
                },
                status_rx,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_data::coordination::{CoordinationError, LeaderLease};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    #[derive(Debug)]
    struct TrackingElector {
        resigned_before_handler_done: Arc<AtomicBool>,
        handler_done: Arc<AtomicBool>,
        resigned: Arc<AtomicBool>,
    }

    impl LeaderElector for TrackingElector {
        fn try_acquire<'a>(
            &'a self,
            role: &'a str,
            candidate_id: &'a str,
            ttl: Duration,
        ) -> BoxFuture<'a, Result<Option<LeaderLease>, CoordinationError>> {
            let lease = LeaderLease {
                role: role.to_string(),
                candidate_id: candidate_id.to_string(),
                term: 1,
                expires_at: Some(rume_foundation::time::monotonic_now() + ttl),
            };
            Box::pin(async move { Ok(Some(lease)) })
        }

        fn renew<'a>(
            &'a self,
            role: &'a str,
            candidate_id: &'a str,
            _term: u64,
            ttl: Duration,
        ) -> BoxFuture<'a, Result<Option<LeaderLease>, CoordinationError>> {
            let lease = LeaderLease {
                role: role.to_string(),
                candidate_id: candidate_id.to_string(),
                term: 1,
                expires_at: Some(rume_foundation::time::monotonic_now() + ttl),
            };
            Box::pin(async move { Ok(Some(lease)) })
        }

        fn resign<'a>(
            &'a self,
            _role: &'a str,
            _candidate_id: &'a str,
            _term: u64,
        ) -> BoxFuture<'a, Result<bool, CoordinationError>> {
            if !self.handler_done.load(Ordering::SeqCst) {
                self.resigned_before_handler_done
                    .store(true, Ordering::SeqCst);
            }
            self.resigned.store(true, Ordering::SeqCst);
            Box::pin(async { Ok(true) })
        }

        fn get_leader<'a>(
            &'a self,
            _role: &'a str,
        ) -> BoxFuture<'a, Result<Option<LeaderLease>, CoordinationError>> {
            Box::pin(async { Ok(None) })
        }
    }

    #[derive(Debug)]
    struct LosingElector {
        handler_started: Arc<AtomicBool>,
    }

    impl LeaderElector for LosingElector {
        fn try_acquire<'a>(
            &'a self,
            role: &'a str,
            candidate_id: &'a str,
            ttl: Duration,
        ) -> BoxFuture<'a, Result<Option<LeaderLease>, CoordinationError>> {
            let lease = LeaderLease {
                role: role.to_string(),
                candidate_id: candidate_id.to_string(),
                term: 1,
                expires_at: Some(rume_foundation::time::monotonic_now() + ttl),
            };
            Box::pin(async move { Ok(Some(lease)) })
        }

        fn renew<'a>(
            &'a self,
            role: &'a str,
            candidate_id: &'a str,
            _term: u64,
            ttl: Duration,
        ) -> BoxFuture<'a, Result<Option<LeaderLease>, CoordinationError>> {
            let started = self.handler_started.load(Ordering::SeqCst);
            let lease = LeaderLease {
                role: role.to_string(),
                candidate_id: candidate_id.to_string(),
                term: 1,
                expires_at: Some(rume_foundation::time::monotonic_now() + ttl),
            };
            Box::pin(async move {
                if started {
                    Err(CoordinationError::Backend("leadership lost".into()))
                } else {
                    Ok(Some(lease))
                }
            })
        }

        fn resign<'a>(
            &'a self,
            _role: &'a str,
            _candidate_id: &'a str,
            _term: u64,
        ) -> BoxFuture<'a, Result<bool, CoordinationError>> {
            Box::pin(async { Ok(true) })
        }

        fn get_leader<'a>(
            &'a self,
            _role: &'a str,
        ) -> BoxFuture<'a, Result<Option<LeaderLease>, CoordinationError>> {
            Box::pin(async { Ok(None) })
        }
    }

    #[tokio::test]
    async fn cron_raw_handler_aborted_on_leadership_loss() {
        struct DropNotify(Arc<Notify>);
        impl Drop for DropNotify {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let handler_started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(Notify::new());
        let mut scheduler = CronScheduler::new(
            Arc::new(LosingElector {
                handler_started: Arc::clone(&handler_started),
            }),
            "cron-cancel-test",
            "node-1",
            Duration::from_millis(300),
        );
        let started = Arc::clone(&handler_started);
        let dropped_handler = Arc::clone(&dropped);
        scheduler
            .register(
                CronJobSpec::new("pending-job", "* * * * * *").unwrap(),
                move || {
                    let started = Arc::clone(&started);
                    let dropped = Arc::clone(&dropped_handler);
                    async move {
                        started.store(true, Ordering::SeqCst);
                        let _guard = DropNotify(dropped);
                        std::future::pending::<Result<(), CronError>>().await
                    }
                },
            )
            .unwrap();

        let _handle = scheduler.start();
        tokio::time::timeout(Duration::from_secs(30), dropped.notified())
            .await
            .expect("a non-cooperative cron handler must be dropped when leadership is lost");
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_handler_before_resigning_leadership() {
        let handler_started = Arc::new(Notify::new());
        let release_handler = Arc::new(Notify::new());
        let handler_done = Arc::new(AtomicBool::new(false));
        let resigned = Arc::new(AtomicBool::new(false));
        let resigned_before_handler_done = Arc::new(AtomicBool::new(false));

        let elector = Arc::new(TrackingElector {
            resigned_before_handler_done: Arc::clone(&resigned_before_handler_done),
            handler_done: Arc::clone(&handler_done),
            resigned: Arc::clone(&resigned),
        });

        let mut scheduler = CronScheduler::new(
            elector,
            "cron-drain-test",
            "node-1",
            Duration::from_millis(200),
        );
        let started_clone = Arc::clone(&handler_started);
        let release_clone = Arc::clone(&release_handler);
        let done_clone = Arc::clone(&handler_done);
        scheduler
            .register(
                CronJobSpec::new("slow-job", "* * * * * *").unwrap(),
                move || {
                    let started = Arc::clone(&started_clone);
                    let release = Arc::clone(&release_clone);
                    let done = Arc::clone(&done_clone);
                    async move {
                        started.notify_one();
                        release.notified().await;
                        done.store(true, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .unwrap();

        let handle = scheduler.start();

        // Wait until the slow handler is actively running.
        tokio::time::timeout(Duration::from_secs(3), handler_started.notified())
            .await
            .expect("slow handler should start");

        // Trigger shutdown in a background task while the handler is still blocked.
        let shutdown_task =
            tokio::spawn(async move { handle.shutdown(Duration::from_secs(3)).await });

        // Give shutdown a moment to progress; leadership must NOT have been resigned yet.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            !resigned.load(Ordering::SeqCst),
            "elector.resign() must not be called while an in-flight handler is still running"
        );

        // Release the slow handler and verify shutdown completes cleanly and resigns afterward.
        release_handler.notify_one();
        shutdown_task
            .await
            .expect("shutdown task panicked")
            .expect("shutdown should succeed");

        assert!(handler_done.load(Ordering::SeqCst));
        assert!(resigned.load(Ordering::SeqCst));
        assert!(
            !resigned_before_handler_done.load(Ordering::SeqCst),
            "resign() was called before the in-flight handler completed"
        );
    }
}
