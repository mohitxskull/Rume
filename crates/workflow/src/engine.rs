//! The replay engine.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::FutureExt;

use crate::entry::Entry;
use crate::error::Error;
use crate::lease::{LeaseHeartbeatGuard, LeaseRenewer, run_cancellable};
use crate::run::{Run, RunJournal};
use crate::store::{BoxFuture, Commit, NewRun, RunId, RunStatus, Store, StoreError};
use crate::workflow::Workflow;

/// Default lease held by one advance before another worker may reclaim it.
///
/// The lease is renewed by [`Engine::advance`] at one third of this duration,
/// and the in-flight step is cancelled if renewal reports the lease lost. Steps
/// are still at-least-once (a crashed worker's step can run again), so make
/// them idempotent.
pub const DEFAULT_ADVANCE_LEASE: Duration = Duration::from_secs(300);

/// Tuning for an [`Engine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    advance_lease: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            advance_lease: DEFAULT_ADVANCE_LEASE,
        }
    }
}

impl EngineConfig {
    /// Creates the default configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets how long an advance holds a run before another worker may reclaim it.
    pub fn advance_lease(mut self, lease: Duration) -> Self {
        self.advance_lease = lease;
        self
    }

    /// Lease held by one advance.
    pub fn lease(&self) -> Duration {
        self.advance_lease
    }
}

/// Renews an advance's lease through its [`Store`].
struct StoreLeaseRenewer<S> {
    store: S,
    id: RunId,
    tenant: Option<String>,
    token: String,
    lease: Duration,
}

impl<S: Store + Clone> LeaseRenewer for StoreLeaseRenewer<S> {
    type Error = StoreError;

    fn lease_ttl(&self) -> Duration {
        self.lease
    }

    fn renew(
        &self,
        clock: &dyn rume_foundation::time::Clock,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        let store = self.store.clone();
        let id = self.id.clone();
        let tenant = self.tenant.clone();
        let token = self.token.clone();
        let lease = self.lease;
        async move {
            let now = clock.now();
            match tenant {
                Some(tenant) => {
                    store
                        .renew_lease_for_tenant(&id, &tenant, &token, lease, now)
                        .await
                }
                None => store.renew_lease(&id, &token, lease, now).await,
            }
        }
    }
}

/// Result of one advance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Advance<O> {
    /// The workflow finished with this output.
    Completed(O),
    /// The run is sleeping until a wake time.
    Suspended {
        /// Next wake time, if known.
        wake_at: Option<DateTime<Utc>>,
    },
    /// Another advance holds the run lease; no work was done.
    ///
    /// `leased_until` is best effort: it is read after the claim fails, so it
    /// is `None` when the lease expired (or the run changed) in between. A
    /// busy advance is not an error; the lease holder owns the continuation.
    Busy {
        /// Expiry of the lease held by the other advance, when known.
        leased_until: Option<DateTime<Utc>>,
    },
    /// The run had already finished; no work was done.
    AlreadyFinished(RunStatus),
}

/// Drives workflows against a [`Store`].
pub struct Engine<S> {
    store: S,
    config: EngineConfig,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl<S: Store> Engine<S> {
    /// Creates an engine over `store` with the default configuration.
    pub fn new(store: S) -> Self {
        Self::with_config(store, EngineConfig::default())
    }

    /// Creates an engine over `store` with explicit tuning.
    pub fn with_config(store: S, config: EngineConfig) -> Self {
        Self {
            store,
            config,
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for run creation and lease claiming.
    ///
    /// Injecting the clock keeps advances deterministic in tests.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns the engine configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Returns the backing store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Persists a new run for `workflow` and returns its ID.
    pub async fn start<W: Workflow>(&self, workflow: &W) -> Result<RunId, Error> {
        self.start_inner(workflow, None).await
    }

    /// Persists a new run owned by `tenant` and returns its ID.
    pub async fn start_for_tenant<W: Workflow>(
        &self,
        tenant: &str,
        workflow: &W,
    ) -> Result<RunId, Error> {
        self.start_inner(workflow, Some(tenant)).await
    }

    async fn start_inner<W: Workflow>(
        &self,
        workflow: &W,
        tenant: Option<&str>,
    ) -> Result<RunId, Error> {
        let id = RunId::generate();
        let input = serde_json::to_vec(workflow)?;
        let now = self.clock.now();

        let run = NewRun {
            id: id.clone(),
            name: W::NAME.to_string(),
            input,
            created_at: now,
        };
        match tenant {
            Some(tenant) => self.store.create_for_tenant(run, tenant).await,
            None => self.store.create(run).await,
        }
        .map_err(store_error)?;

        Ok(id)
    }

    /// Persists a new run inside an existing database transaction.
    ///
    /// The run commits or rolls back with the caller's transaction, so a
    /// workflow can be started atomically with other writes.
    pub async fn start_tx<W: Workflow, T: rume_data::persistence::DatabaseTransaction>(
        &self,
        tx: &mut T,
        workflow: &W,
    ) -> Result<RunId, Error> {
        let id = RunId::generate();
        let input = serde_json::to_vec(workflow)?;
        let run = NewRun {
            id: id.clone(),
            name: W::NAME.to_string(),
            input,
            created_at: self.clock.now(),
        };
        self.store
            .create_in_tx(tx, run)
            .await
            .map_err(store_error)?;
        Ok(id)
    }

    /// Executes one advance of run `id` as workflow type `W`.
    ///
    /// Replays the workflow from the top, returns recorded step results, runs
    /// new steps, and commits new journal entries with the resulting status in
    /// one store operation.
    ///
    /// The advance claims the run lease first. If another advance already holds
    /// it, [`Advance::Busy`] is returned and no workflow code runs. While the
    /// workflow executes, the lease is renewed at one third of
    /// [`DEFAULT_ADVANCE_LEASE`]; if renewal reports the lease lost, the
    /// in-flight step is dropped and an [`Error::Store`] lease-lost error is
    /// returned without committing. A panic or a failed commit leaves the lease
    /// in place until it expires, so recovery can reclaim the run.
    pub async fn advance<W: Workflow>(&self, id: &RunId) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        self.advance_inner::<W>(id, None).await
    }

    /// Executes one advance of `id` as tenant `tenant`.
    ///
    /// Shares the replay/lease logic with [`Self::advance`], but every store
    /// operation is scoped to the tenant so another tenant's run can never be
    /// claimed or committed.
    pub async fn advance_for_tenant<W: Workflow>(
        &self,
        tenant: &str,
        id: &RunId,
    ) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        self.advance_inner::<W>(id, Some(tenant)).await
    }

    async fn advance_inner<W: Workflow>(
        &self,
        id: &RunId,
        tenant: Option<&str>,
    ) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        let lease = self.config.advance_lease;
        let now = self.clock.now();
        let claimed = match tenant {
            Some(tenant) => {
                self.store
                    .claim_run_for_tenant(id, tenant, lease, now)
                    .await
            }
            None => self.store.claim_run(id, lease, now).await,
        }
        .map_err(store_error)?;
        let Some(record) = claimed else {
            let record = match tenant {
                Some(tenant) => self.store.load_for_tenant(id, tenant).await,
                None => self.store.load(id).await,
            }
            .map_err(store_error)?;
            return match record {
                None => Err(Error::Store(format!("workflow run '{id}' not found"))),
                Some(record) if record.status.is_terminal() => {
                    Ok(Advance::AlreadyFinished(record.status))
                }
                Some(record) => Ok(Advance::Busy {
                    leased_until: record.leased_until,
                }),
            };
        };
        let lease_token = record
            .lease_token
            .clone()
            .ok_or_else(|| Error::Store(format!("claimed run '{id}' has no lease token")))?;

        // Why: a run stores only its input, so advancing it as the wrong
        // workflow type would decode into the wrong shape (or silently succeed
        // for structurally similar types) and corrupt its journal.
        if record.name != W::NAME {
            self.release_lease(id, tenant, &lease_token).await;
            return Err(Error::WorkflowMismatch {
                expected: record.name.clone(),
                actual: W::NAME.to_string(),
            });
        }

        let workflow: W = match serde_json::from_slice(&record.input) {
            Ok(workflow) => workflow,
            Err(err) => {
                self.release_lease(id, tenant, &lease_token).await;
                return Err(Error::from(err));
            }
        };
        let recorded = record.entries.clone();
        let journal = Arc::new(StoreJournal {
            store: self.store.clone(),
            id: id.clone(),
            tenant: tenant.map(str::to_string),
            lease_token: lease_token.clone(),
        });
        let run = Run::new(id.clone(), now, recorded).with_journal(journal);

        // Why: hold the advance lease with a heartbeat while the workflow runs;
        // a long step must not be reclaimed by recovery mid-flight. The guard
        // aborts its renewal task when dropped, and stays alive through the
        // final commit so the commit itself is still under the lease.
        let lease_guard = LeaseHeartbeatGuard::spawn(StoreLeaseRenewer {
            store: self.store.clone(),
            id: id.clone(),
            tenant: tenant.map(|tenant| tenant.to_string()),
            token: lease_token.clone(),
            lease,
        });
        let lost = lease_guard.lost();

        let outcome = {
            let guarded = std::panic::AssertUnwindSafe(workflow.run(&run)).catch_unwind();
            run_cancellable(guarded, Some(&lost)).await
        };
        let flush = run.flush_pending().await;
        let replay_check = run.finish_replay();
        let entries = run.take_new_entries();
        let Some(outcome) = outcome else {
            drop(lease_guard);
            self.release_lease(id, tenant, &lease_token).await;
            return Err(Error::Store(format!(
                "workflow run '{id}' lease lost during advance; in-flight step cancelled"
            )));
        };
        let result = match outcome {
            Ok(result) => result,
            Err(panic) => {
                drop(lease_guard);
                self.release_lease(id, tenant, &lease_token).await;
                std::panic::resume_unwind(panic);
            }
        };
        if let Err(err) = flush {
            drop(lease_guard);
            self.release_lease(id, tenant, &lease_token).await;
            return Err(err);
        }
        if let Err(err) = replay_check {
            drop(lease_guard);
            self.release_lease(id, tenant, &lease_token).await;
            return Err(err);
        }

        // Why: a workflow may swallow the suspension error from `sleep`; the
        // recorded sleep still means the run must suspend, never complete.
        let result = match result {
            Ok(_) if run.suspension().is_some() => {
                Err(run.suspension().expect("checked suspension"))
            }
            other => other,
        };

        let committed = match result {
            Ok(output) => {
                let bytes = serde_json::to_vec(&output)?;
                self.commit_run(
                    id,
                    tenant,
                    Commit {
                        entries,
                        status: RunStatus::Completed,
                        wake_at: None,
                        output: Some(bytes),
                        error: None,
                        lease_token: Some(lease_token.clone()),
                        updated_at: now,
                    },
                )
                .await
                .map(|()| Advance::Completed(output))
            }
            Err(Error::Suspended { wake_at }) => self
                .commit_run(
                    id,
                    tenant,
                    Commit {
                        entries,
                        status: RunStatus::Sleeping,
                        wake_at,
                        output: None,
                        error: None,
                        lease_token: Some(lease_token.clone()),
                        updated_at: now,
                    },
                )
                .await
                .map(|()| Advance::Suspended { wake_at }),
            Err(err) => self
                .commit_run(
                    id,
                    tenant,
                    Commit {
                        entries,
                        status: RunStatus::Failed,
                        wake_at: None,
                        output: None,
                        error: Some(err.to_string()),
                        lease_token: Some(lease_token.clone()),
                        updated_at: now,
                    },
                )
                .await
                .and_then(|()| Err(err)),
        };

        if committed.is_err() {
            self.release_lease(id, tenant, &lease_token).await;
        }
        drop(lease_guard);
        committed
    }

    /// Best-effort lease release after an aborted advance.
    async fn release_lease(&self, id: &RunId, tenant: Option<&str>, token: &str) {
        let _ = match tenant {
            Some(tenant) => self.store.release_lease_for_tenant(id, tenant, token).await,
            None => self.store.release_lease(id, token).await,
        };
    }

    async fn commit_run(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        commit: Commit,
    ) -> Result<(), Error> {
        let result = match tenant {
            Some(tenant) => self.store.commit_for_tenant(id, tenant, commit).await,
            None => self.store.commit(id, commit).await,
        };
        result.map_err(store_error)
    }

    /// Cancels a non-terminal run.
    pub async fn cancel(&self, id: &RunId, reason: Option<String>) -> Result<bool, Error> {
        self.store.cancel(id, reason).await.map_err(store_error)
    }

    /// Cancels a non-terminal run owned by `tenant`.
    pub async fn cancel_for_tenant(
        &self,
        tenant: &str,
        id: &RunId,
        reason: Option<String>,
    ) -> Result<bool, Error> {
        self.store
            .cancel_for_tenant(id, tenant, reason)
            .await
            .map_err(store_error)
    }

    /// Starts `workflow` and advances it once.
    pub async fn start_and_advance<W: Workflow>(
        &self,
        workflow: W,
    ) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        let id = self.start(&workflow).await?;
        self.advance::<W>(&id).await
    }
}

/// Commits journal entries through the run's advance lease.
struct StoreJournal<S: Store> {
    store: S,
    id: RunId,
    tenant: Option<String>,
    lease_token: String,
}

impl<S: Store> RunJournal for StoreJournal<S> {
    fn append<'a>(&'a self, entry: Entry) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.store
                .append_entry_scoped(&self.id, self.tenant.as_deref(), &self.lease_token, entry)
                .await
                .map_err(store_error)
        })
    }
}

fn store_error(err: StoreError) -> Error {
    Error::Store(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Run;
    use crate::store::InMemoryStore;
    use crate::workflow::Workflow;

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct Counter;

    impl Workflow for Counter {
        const NAME: &'static str = "counter";
        type Output = u8;

        async fn run(self, _run: &Run) -> Result<u8, Error> {
            Ok(7)
        }
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct TwoSteps;

    impl Workflow for TwoSteps {
        const NAME: &'static str = "two-steps";
        type Output = u8;

        async fn run(self, run: &Run) -> Result<u8, Error> {
            let first: u32 = run.step("first", async { Ok(1u32) }).await?;
            let _second: u32 = run
                .step("second", async { panic!("step two boom") })
                .await?;
            Ok(first as u8)
        }
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct SwallowSleep;

    impl Workflow for SwallowSleep {
        const NAME: &'static str = "swallow-sleep";
        type Output = u8;

        async fn run(self, run: &Run) -> Result<u8, Error> {
            let _ = run.sleep(std::time::Duration::from_secs(60)).await;
            Ok(7)
        }
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct Wrong;

    impl Workflow for Wrong {
        const NAME: &'static str = "wrong";
        type Output = u8;

        async fn run(self, _run: &Run) -> Result<u8, Error> {
            Ok(0)
        }
    }

    static FLAKY_ATTEMPTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct Flaky;

    impl Workflow for Flaky {
        const NAME: &'static str = "flaky";
        type Output = u8;

        async fn run(self, run: &Run) -> Result<u8, Error> {
            run.step("flaky", async {
                let attempt = FLAKY_ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == 0 {
                    Err(Error::msg("transient failure"))
                } else {
                    Ok(7u8)
                }
            })
            .await
        }
    }

    #[tokio::test]
    async fn step1_persisted_immediately_when_step2_panics() {
        use futures_util::FutureExt;

        let engine = Engine::new(InMemoryStore::new());
        let id = engine.start(&TwoSteps).await.expect("start");

        let result = std::panic::AssertUnwindSafe(engine.advance::<TwoSteps>(&id))
            .catch_unwind()
            .await;
        assert!(result.is_err(), "the second step panics");

        let record = engine.store().record(&id).expect("record");
        let keys: Vec<String> = record.entries.iter().map(Entry::key).collect();
        assert!(
            keys.contains(&"step:first".to_string()),
            "first step must be durable before the panic: {keys:?}"
        );
        assert!(record.lease_token.is_none(), "panic must release the lease");
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct SleepThenStep;

    impl Workflow for SleepThenStep {
        const NAME: &'static str = "sleep-then-step";
        type Output = u8;

        async fn run(self, run: &Run) -> Result<u8, Error> {
            run.sleep(std::time::Duration::ZERO).await?;
            let value: u32 = run.step("after", async { Ok(5u32) }).await?;
            Ok(value as u8)
        }
    }

    #[tokio::test]
    async fn resume_after_sleep_runs_next_step_without_duplicating_the_journal() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine.start(&SleepThenStep).await.expect("start");
        let first = engine.advance::<SleepThenStep>(&id).await.expect("first");
        assert!(matches!(first, Advance::Suspended { .. }), "{first:?}");
        let second = engine.advance::<SleepThenStep>(&id).await;
        assert!(matches!(second, Ok(Advance::Completed(5))), "{second:?}");
        // The sleep was journaled once, not once per advance plus commit.
        let entries = engine.store().record(&id).expect("record").entries;
        assert_eq!(
            entries.iter().filter(|e| e.kind() == "sleep").count(),
            1,
            "sleep entry must be journaled exactly once: {entries:?}"
        );
    }

    #[tokio::test]
    async fn swallowed_sleep_does_not_complete_workflow() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine.start(&SwallowSleep).await.expect("start");
        let advance = engine
            .advance::<SwallowSleep>(&id)
            .await
            .expect("advance suspends");
        assert!(matches!(advance, Advance::Suspended { .. }), "{advance:?}");
        assert_eq!(
            engine.store().record(&id).expect("record").status,
            RunStatus::Sleeping
        );
    }

    #[tokio::test]
    async fn advance_with_wrong_workflow_type_fails_and_releases_the_lease() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine.start(&Counter).await.expect("start");

        let err = engine
            .advance::<Wrong>(&id)
            .await
            .expect_err("wrong workflow type");
        assert!(matches!(err, Error::WorkflowMismatch { .. }), "{err:?}");
        let record = engine.store().record(&id).expect("record");
        assert!(
            record.lease_token.is_none(),
            "mismatch must release the lease"
        );
    }

    #[tokio::test]
    async fn retry_reexecutes_previously_failed_transient_step() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine.start(&Flaky).await.expect("start");
        let first = engine.advance::<Flaky>(&id).await;
        assert!(first.is_err(), "first attempt fails");

        assert!(engine.store().retry(&id).await.expect("retry"));
        let second = engine.advance::<Flaky>(&id).await.expect("advance");
        assert_eq!(second, Advance::Completed(7));
        assert_eq!(
            FLAKY_ATTEMPTS.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the failed step must run again after retry"
        );
    }

    #[tokio::test]
    async fn tenant_advance_only_sees_its_own_run() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine
            .start_for_tenant("tenant-a", &Counter)
            .await
            .expect("start");

        let err = engine
            .advance_for_tenant::<Counter>("tenant-b", &id)
            .await
            .expect_err("cross-tenant advance must fail");
        assert!(err.to_string().contains("not found"), "{err}");

        let advance = engine
            .advance_for_tenant::<Counter>("tenant-a", &id)
            .await
            .expect("owner advance");
        assert_eq!(advance, Advance::Completed(7));

        let unscoped = engine
            .advance::<Counter>(&id)
            .await
            .expect_err("unscoped advance must not see tenant rows");
        assert!(unscoped.to_string().contains("not found"), "{unscoped}");
    }

    #[tokio::test]
    async fn tenant_cancel_only_cancels_own_run() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine
            .start_for_tenant("tenant-a", &Counter)
            .await
            .expect("start");
        assert!(
            !engine
                .cancel_for_tenant("tenant-b", &id, None)
                .await
                .expect("cancel b")
        );
        assert!(
            engine
                .cancel_for_tenant("tenant-a", &id, None)
                .await
                .expect("cancel a")
        );
    }

    #[tokio::test]
    async fn run_creation_uses_the_injected_clock() {
        use chrono::TimeZone as _;

        let frozen = chrono::Utc
            .timestamp_opt(1_000, 0)
            .single()
            .expect("valid instant");
        let clock: Arc<dyn rume_foundation::time::Clock> =
            Arc::new(rume_foundation::time::TestClock::frozen_at(frozen));
        let store = InMemoryStore::default();
        let engine = Engine::new(store.clone()).with_clock(clock);

        let id = engine.start(&Counter).await.expect("start");
        let record = store.load(&id).await.expect("load").expect("run exists");
        assert_eq!(
            record.created_at, frozen,
            "the engine must read its injected clock"
        );
    }
}
