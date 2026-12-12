//! Workflow execution over the Rume job queue.
//!
//! [`WorkflowRegistry`] maps a stable workflow name to a type-erased advance
//! handler. [`WorkflowWorker`] is a [`JobHandler`](rume_messaging::jobs::JobHandler)
//! for [`AdvanceJob`]: it advances the run and, when the run suspends, schedules
//! the next advance with the remaining delay.
//!
//! Scheduling is behind [`WorkflowScheduler`] so the worker can be tested
//! without a live queue; [`QueueScheduler`] is the production implementation.

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rume_foundation::time::{Clock, SystemClock};
use rume_messaging::jobs::{
    BoxFuture as JobBoxFuture, Job, JobContext, JobError, JobHandler, JobQueue,
};
use serde::{Deserialize, Serialize};

use crate::engine::{Advance, Engine};
use crate::error::Error;
use crate::store::{BoxFuture, RunId, RunStatus, Store};

/// Job that advances one workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvanceJob {
    /// Run to advance.
    pub run_id: RunId,
    /// Workflow name, used to select the registered handler.
    pub workflow: String,
    /// Owning tenant, when the run lives in a tenant namespace.
    ///
    /// The worker advances the run under this scope; `None` is the
    /// single-tenant/default namespace. Defaulted on deserialization so jobs
    /// queued before the field existed stay valid.
    #[serde(default)]
    pub tenant: Option<String>,
}

impl AdvanceJob {
    /// Creates an advance job.
    pub fn new(run_id: RunId, workflow: impl Into<String>) -> Self {
        Self {
            run_id,
            workflow: workflow.into(),
            tenant: None,
        }
    }

    /// Advances the run under `tenant` scope.
    #[must_use]
    pub fn with_tenant(mut self, tenant: impl Into<String>) -> Self {
        self.tenant = Some(tenant.into());
        self
    }
}

impl Job for AdvanceJob {
    const NAME: &'static str = "rume.workflow.advance";
}

/// Result of advancing a run, with the output erased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvanceOutcome {
    /// The workflow finished.
    Completed,
    /// The run is sleeping until a wake time (or waiting for an external resume).
    Suspended {
        /// Next wake time, if known.
        wake_at: Option<DateTime<Utc>>,
    },
    /// Another advance holds the run lease; nothing was done.
    Busy {
        /// Expiry of the other advance's lease, when known.
        leased_until: Option<DateTime<Utc>>,
    },
    /// The run was already terminal.
    AlreadyFinished(RunStatus),
}

impl<O> From<Advance<O>> for AdvanceOutcome {
    fn from(advance: Advance<O>) -> Self {
        match advance {
            Advance::Completed(_) => Self::Completed,
            Advance::Suspended { wake_at } => Self::Suspended { wake_at },
            Advance::Busy { leased_until } => Self::Busy { leased_until },
            Advance::AlreadyFinished(status) => Self::AlreadyFinished(status),
        }
    }
}

/// Schedules a follow-up advance after a suspension.
pub trait WorkflowScheduler: Send + Sync + 'static {
    /// Schedules `job` after `delay`.
    fn schedule(&self, job: AdvanceJob, delay: Duration) -> BoxFuture<'_, Result<(), String>>;
}

/// [`WorkflowScheduler`] backed by a Rume [`JobQueue`].
#[derive(Debug)]
pub struct QueueScheduler<Q: JobQueue> {
    queue: Arc<Q>,
}

impl<Q: JobQueue> QueueScheduler<Q> {
    /// Creates a scheduler over `queue`.
    pub fn new(queue: Arc<Q>) -> Self {
        Self { queue }
    }
}

impl<Q: JobQueue> WorkflowScheduler for QueueScheduler<Q> {
    fn schedule(&self, job: AdvanceJob, delay: Duration) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.queue
                .enqueue_delayed(job, delay)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
    }
}

trait ErasedWorkflow<S: Store>: Send + Sync {
    fn advance<'a>(
        &'a self,
        engine: &'a Engine<S>,
        tenant: Option<&'a str>,
        id: &'a RunId,
    ) -> BoxFuture<'a, Result<AdvanceOutcome, Error>>;
}

struct TypedWorkflow<W>(PhantomData<W>);

impl<W: crate::workflow::Workflow, S: Store + Clone> ErasedWorkflow<S> for TypedWorkflow<W> {
    fn advance<'a>(
        &'a self,
        engine: &'a Engine<S>,
        tenant: Option<&'a str>,
        id: &'a RunId,
    ) -> BoxFuture<'a, Result<AdvanceOutcome, Error>> {
        Box::pin(async move {
            match tenant {
                Some(tenant) => engine
                    .advance_for_tenant::<W>(tenant, id)
                    .await
                    .map(Into::into),
                None => engine.advance::<W>(id).await.map(Into::into),
            }
        })
    }
}

/// Registry of workflow types by stable name.
pub struct WorkflowRegistry<S: Store> {
    handlers: BTreeMap<&'static str, Arc<dyn ErasedWorkflow<S>>>,
}

impl<S: Store> Default for WorkflowRegistry<S> {
    fn default() -> Self {
        Self {
            handlers: BTreeMap::new(),
        }
    }
}

impl<S: Store + Clone> WorkflowRegistry<S> {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `W`, replacing any existing handler with the same name.
    pub fn register<W: crate::workflow::Workflow>(&mut self) -> &mut Self {
        self.handlers
            .insert(W::NAME, Arc::new(TypedWorkflow::<W>(PhantomData)));
        self
    }

    /// Whether a workflow is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.handlers.contains_key(name)
    }

    /// Registered workflow names in sorted order.
    pub fn names(&self) -> Vec<&'static str> {
        self.handlers.keys().copied().collect()
    }

    /// Advances `id` using the handler registered for `name`, under `tenant`.
    pub fn advance<'a>(
        &'a self,
        engine: &'a Engine<S>,
        tenant: Option<&'a str>,
        name: &str,
        id: &'a RunId,
    ) -> BoxFuture<'a, Result<AdvanceOutcome, Error>> {
        match self.handlers.get(name) {
            Some(handler) => handler.advance(engine, tenant, id),
            None => {
                let name = name.to_string();
                Box::pin(async move { Err(Error::Failed(format!("unknown workflow '{name}'"))) })
            }
        }
    }
}

/// Job handler that advances workflow runs and reschedules suspended ones.
pub struct WorkflowWorker<S: Store> {
    engine: Arc<Engine<S>>,
    registry: Arc<WorkflowRegistry<S>>,
    scheduler: Arc<dyn WorkflowScheduler>,
    clock: Arc<dyn Clock>,
}

impl<S: Store + Clone> WorkflowWorker<S> {
    /// Creates a worker.
    pub fn new(
        engine: Arc<Engine<S>>,
        registry: Arc<WorkflowRegistry<S>>,
        scheduler: Arc<dyn WorkflowScheduler>,
    ) -> Self {
        Self {
            engine,
            registry,
            scheduler,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` to compute the delay before a suspended run resumes.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl<S: Store + Clone> JobHandler<AdvanceJob> for WorkflowWorker<S> {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        job: AdvanceJob,
    ) -> JobBoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            if !self.registry.contains(&job.workflow) {
                return Err(JobError::Fatal(format!(
                    "unknown workflow '{}'",
                    job.workflow
                )));
            }

            match self
                .registry
                .advance(
                    &self.engine,
                    job.tenant.as_deref(),
                    &job.workflow,
                    &job.run_id,
                )
                .await
            {
                Ok(AdvanceOutcome::Suspended {
                    wake_at: Some(wake_at),
                }) => {
                    let delay = (wake_at - self.clock.now())
                        .to_std()
                        .unwrap_or(Duration::ZERO);
                    self.scheduler
                        .schedule(job, delay)
                        .await
                        .map_err(JobError::Retryable)?;
                }
                // Another worker owns the run (and its continuation); recovery
                // requeues it if that worker dies before releasing the lease.
                Ok(AdvanceOutcome::Busy { .. }) => {}
                // No wake time means the run waits for an external resume; the
                // resume path enqueues the next advance.
                Ok(_) => {}
                Err(Error::Store(message)) => return Err(JobError::Retryable(message)),
                Err(err) => return Err(JobError::Fatal(err.to_string())),
            }

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    // Why: needed for trait-method resolution on the MSRV toolchain;
    // newer compilers resolve it without the import.
    #[allow(unused_imports)]
    use rume_messaging::jobs::JobHandler as _;
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::store::InMemoryStore;
    use crate::{Run, Workflow};

    #[derive(Debug, Default)]
    struct RecordingScheduler {
        scheduled: Mutex<Vec<(AdvanceJob, Duration)>>,
    }

    impl WorkflowScheduler for RecordingScheduler {
        fn schedule(&self, job: AdvanceJob, delay: Duration) -> BoxFuture<'_, Result<(), String>> {
            self.scheduled.lock().unwrap().push((job, delay));
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct Sleeper;

    impl Workflow for Sleeper {
        const NAME: &'static str = "sleeper";
        type Output = u8;

        async fn run(self, run: &Run) -> Result<u8, Error> {
            run.sleep(Duration::from_secs(3600)).await?;
            Ok(1)
        }
    }

    fn worker(
        scheduler: Arc<RecordingScheduler>,
    ) -> (WorkflowWorker<InMemoryStore>, Arc<Engine<InMemoryStore>>) {
        let engine = Arc::new(Engine::new(InMemoryStore::new()));
        let mut registry = WorkflowRegistry::new();
        registry.register::<Sleeper>();
        let worker = WorkflowWorker::new(Arc::clone(&engine), Arc::new(registry), scheduler);
        (worker, engine)
    }

    fn ctx() -> JobContext {
        JobContext::new("job-1", 1, 3)
    }

    #[tokio::test]
    async fn suspended_delay_is_measured_from_the_injected_clock() {
        let scheduler = Arc::new(RecordingScheduler::default());
        // Freeze the clock ten minutes in the past: the run's wake time still
        // comes from real time, so an ambient-clock delay would be ~3600s.
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now() - chrono::Duration::seconds(600),
        ));
        let engine = Arc::new(Engine::new(InMemoryStore::new()));
        let mut registry = WorkflowRegistry::new();
        registry.register::<Sleeper>();
        let worker = WorkflowWorker::new(
            Arc::clone(&engine),
            Arc::new(registry),
            Arc::clone(&scheduler) as Arc<dyn WorkflowScheduler>,
        )
        .with_clock(clock);
        let id = engine.start(&Sleeper).await.expect("start");

        worker
            .handle(&ctx(), AdvanceJob::new(id, "sleeper"))
            .await
            .expect("advance");

        let scheduled = scheduler.scheduled.lock().unwrap();
        let delay = scheduled[0].1;
        assert!(
            delay > Duration::from_secs(4_100),
            "delay must be measured from the injected clock, got {delay:?}"
        );
    }

    #[tokio::test]
    async fn suspended_run_schedules_the_next_advance() {
        let scheduler = Arc::new(RecordingScheduler::default());
        let (worker, engine) = worker(Arc::clone(&scheduler));
        let id = engine.start(&Sleeper).await.expect("start");

        worker
            .handle(&ctx(), AdvanceJob::new(id, "sleeper"))
            .await
            .expect("advance");

        let scheduled = scheduler.scheduled.lock().unwrap();
        assert_eq!(scheduled.len(), 1);
        assert_eq!(scheduled[0].0.workflow, "sleeper");
        assert!(
            scheduled[0].1 <= Duration::from_secs(3600)
                && scheduled[0].1 > Duration::from_secs(3500),
            "unexpected delay {:?}",
            scheduled[0].1
        );
    }

    #[tokio::test]
    async fn tenant_job_advances_the_tenant_run_and_keeps_the_scope() {
        let scheduler = Arc::new(RecordingScheduler::default());
        let (worker, engine) = worker(Arc::clone(&scheduler));
        let id = engine
            .start_for_tenant("acme", &Sleeper)
            .await
            .expect("start");

        // Why: the unscoped job must not see a tenant-owned run.
        let err = worker
            .handle(&ctx(), AdvanceJob::new(id.clone(), "sleeper"))
            .await
            .expect_err("unscoped job cannot advance a tenant run");
        assert!(matches!(err, JobError::Retryable(_)));

        worker
            .handle(&ctx(), AdvanceJob::new(id, "sleeper").with_tenant("acme"))
            .await
            .expect("tenant advance");

        let scheduled = scheduler.scheduled.lock().unwrap();
        assert_eq!(scheduled.len(), 1);
        assert_eq!(
            scheduled[0].0.tenant.as_deref(),
            Some("acme"),
            "the follow-up advance must keep the tenant scope"
        );
    }

    #[tokio::test]
    async fn unknown_workflow_is_fatal() {
        let scheduler = Arc::new(RecordingScheduler::default());
        let (worker, _engine) = worker(scheduler);

        let err = worker
            .handle(&ctx(), AdvanceJob::new(RunId::from("run-1"), "missing"))
            .await
            .expect_err("unknown workflow");
        assert!(matches!(err, JobError::Fatal(_)));
    }

    #[tokio::test]
    async fn missing_run_is_retryable() {
        let scheduler = Arc::new(RecordingScheduler::default());
        let (worker, _engine) = worker(scheduler);

        let err = worker
            .handle(&ctx(), AdvanceJob::new(RunId::from("missing"), "sleeper"))
            .await
            .expect_err("missing run");
        assert!(matches!(err, JobError::Retryable(_)));
    }

    #[tokio::test]
    async fn registry_dispatches_by_name() {
        let engine = Engine::new(InMemoryStore::new());
        let mut registry = WorkflowRegistry::new();
        registry.register::<Sleeper>();
        assert!(registry.contains("sleeper"));
        assert_eq!(registry.names(), ["sleeper"]);

        let id = engine.start(&Sleeper).await.expect("start");
        let outcome = registry
            .advance(&engine, None, "sleeper", &id)
            .await
            .expect("advance");
        assert!(matches!(outcome, AdvanceOutcome::Suspended { .. }));

        let err = registry
            .advance(&engine, None, "missing", &id)
            .await
            .expect_err("unknown");
        assert!(err.to_string().contains("unknown workflow"));
    }
}
