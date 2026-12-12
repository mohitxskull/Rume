//! Model-based (state machine) test for the durable job queue lifecycle.
//!
//! The reference model tracks one entry per enqueued job, keyed by a unique,
//! monotonically increasing priority so the database's `priority DESC` claim
//! order is unambiguous, plus the ordered list of in-flight jobs. The concrete
//! system under test is a real `SqliteJobQueue` over an in-memory database.
//!
//! After every transition the invariants compare the model to the database row
//! by row:
//!
//! * each job is exactly one of `pending`, `in_flight`, `completed`, or
//!   `dead_letter`, and `pending + in_flight + completed + dead == total`;
//! * only in-flight jobs hold a lease token (and an assigned worker);
//! * the attempt counter matches the model exactly. `defer` is the one
//!   intentional decrease: it rolls back the attempt consumed by the claim so a
//!   deferred job does not consume a retry;
//! * a stale lease token cannot ack an in-flight job.
//!
//! The proptest-state-machine API is synchronous, so async queue calls are
//! driven with a shared Tokio runtime via `Runtime::block_on` inside each
//! transition. No wall-clock sleeps are used for synchronization.

#![cfg(feature = "sqlite")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::time::Duration;

use proptest::prelude::*;
use proptest::strategy::Union;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use rume_data::persistence::SqliteBackend;
use rume_data::persistence::backend::DatabaseBackend;
use rume_messaging::jobs::{Job, JobError, JobQueue, QueuedJob, SqliteJobQueue};
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;

const SELECT_JOBS: &str = "SELECT id, status, attempt, lease_token, assigned_worker FROM rume_jobs";

/// A job type whose only payload is the unique priority assigned by the model.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PriorityJob {
    prio: i32,
}

impl Job for PriorityJob {
    const NAME: &'static str = "proptest.priority_job";

    fn priority(&self) -> i32 {
        self.prio
    }
}

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| Runtime::new().expect("tokio runtime"))
}

// ---------------------------------------------------------------------------
// Reference model
// ---------------------------------------------------------------------------

/// Lifecycle status of a job in the reference model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelStatus {
    Pending,
    InFlight,
    Completed,
    Dead,
}

impl ModelStatus {
    fn as_str(&self) -> &'static str {
        match self {
            ModelStatus::Pending => "pending",
            ModelStatus::InFlight => "in_flight",
            ModelStatus::Completed => "completed",
            ModelStatus::Dead => "dead_letter",
        }
    }

    fn bucket(&self) -> usize {
        match self {
            ModelStatus::Pending => 0,
            ModelStatus::InFlight => 1,
            ModelStatus::Completed => 2,
            ModelStatus::Dead => 3,
        }
    }
}

/// One modeled job. Attempt counts mirror what the queue persists.
#[derive(Debug, Clone, Copy)]
struct ModelJob {
    status: ModelStatus,
    attempt: u32,
}

/// Abstract state: jobs keyed by unique priority plus the ordered in-flight list.
#[derive(Debug, Clone, Default)]
struct ModelState {
    jobs: BTreeMap<i32, ModelJob>,
    /// Priorities of in-flight jobs, in claim order. Index = slot used by the
    /// ack/nack/defer/dead-letter transitions.
    in_flight: Vec<i32>,
    next_priority: i32,
}

/// Operations the model can perform.
#[derive(Debug, Clone, Copy)]
enum JobTransition {
    Enqueue,
    Dequeue,
    Ack(usize),
    Nack(usize),
    Defer(usize),
    DeadLetter(usize),
    /// Acknowledging with a token that is not the job's live lease token.
    StaleAck(usize),
}

struct JobQueueModel;

impl ReferenceStateMachine for JobQueueModel {
    type State = ModelState;
    type Transition = JobTransition;

    fn init_state() -> BoxedStrategy<Self::State> {
        Just(ModelState::default()).boxed()
    }

    fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
        let mut options: Vec<BoxedStrategy<Self::Transition>> = vec![
            Just(JobTransition::Enqueue).boxed(),
            Just(JobTransition::Dequeue).boxed(),
        ];
        for slot in 0..state.in_flight.len() {
            options.push(Just(JobTransition::Ack(slot)).boxed());
            options.push(Just(JobTransition::Nack(slot)).boxed());
            options.push(Just(JobTransition::Defer(slot)).boxed());
            options.push(Just(JobTransition::DeadLetter(slot)).boxed());
            options.push(Just(JobTransition::StaleAck(slot)).boxed());
        }
        Union::new(options).boxed()
    }

    fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
        match *transition {
            JobTransition::Ack(slot)
            | JobTransition::Nack(slot)
            | JobTransition::Defer(slot)
            | JobTransition::DeadLetter(slot)
            | JobTransition::StaleAck(slot) => slot < state.in_flight.len(),
            JobTransition::Enqueue | JobTransition::Dequeue => true,
        }
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match *transition {
            JobTransition::Enqueue => {
                let priority = state.next_priority;
                state.next_priority += 1;
                let job = ModelJob {
                    status: ModelStatus::Pending,
                    attempt: 0,
                };
                state.jobs.insert(priority, job);
            }
            JobTransition::Dequeue => {
                // The SQL claim orders by `priority DESC`, and priorities are
                // unique, so the highest-priority pending job is deterministic.
                let next = state
                    .jobs
                    .iter()
                    .filter(|(_, job)| job.status == ModelStatus::Pending)
                    .map(|(priority, _)| *priority)
                    .max();
                if let Some(priority) = next {
                    let job = state.jobs.get_mut(&priority).expect("pending job exists");
                    job.status = ModelStatus::InFlight;
                    job.attempt += 1;
                    state.in_flight.push(priority);
                }
            }
            JobTransition::Ack(slot) => {
                let priority = state.in_flight.remove(slot);
                let job = state.jobs.get_mut(&priority).expect("job exists");
                job.status = ModelStatus::Completed;
            }
            JobTransition::Nack(slot) => {
                let priority = state.in_flight.remove(slot);
                let job = state.jobs.get_mut(&priority).expect("job exists");
                job.status = ModelStatus::Pending;
            }
            JobTransition::Defer(slot) => {
                let priority = state.in_flight.remove(slot);
                let job = state.jobs.get_mut(&priority).expect("job exists");
                job.status = ModelStatus::Pending;
                // `defer` deliberately refunds the attempt consumed by the claim.
                job.attempt = job.attempt.saturating_sub(1);
            }
            JobTransition::DeadLetter(slot) => {
                let priority = state.in_flight.remove(slot);
                let job = state.jobs.get_mut(&priority).expect("job exists");
                job.status = ModelStatus::Dead;
            }
            JobTransition::StaleAck(_) => {
                // Must be rejected; the model does not change.
            }
        }
        state
    }
}

// ---------------------------------------------------------------------------
// Concrete system under test
// ---------------------------------------------------------------------------

/// Concrete state: the real queue plus the bookkeeping needed to map model
/// priorities onto the random ids the queue generates.
struct Sut {
    runtime: &'static Runtime,
    queue: SqliteJobQueue,
    /// Priority -> real job id.
    ids: BTreeMap<i32, String>,
    /// Priorities that are pending or in flight (i.e. not terminal).
    active: BTreeSet<i32>,
    /// Claimed jobs in claim order; index mirrors the model's `in_flight`.
    in_flight: Vec<QueuedJob>,
    next_priority: i32,
}

impl Sut {
    fn pending_priority(&self) -> Option<i32> {
        // Highest priority that is active but not currently claimed.
        let pending =
            |priority: &&i32| !self.in_flight.iter().any(|job| job.priority == **priority);
        self.active.iter().rev().find(pending).copied()
    }

    fn lease_token(job: &QueuedJob) -> String {
        job.lease_token
            .clone()
            .expect("claimed job must carry a lease token")
            .as_str()
            .to_string()
    }
}

/// One persisted `rume_jobs` row, decoded for the invariant checks.
struct RowSnapshot {
    status: String,
    attempt: u32,
    lease: Option<String>,
    worker: Option<String>,
}

struct JobQueueStateMachine;

impl StateMachineTest for JobQueueStateMachine {
    type SystemUnderTest = Sut;
    type Reference = JobQueueModel;

    fn init_test(_ref_state: &ModelState) -> Sut {
        let runtime = runtime();
        let queue = runtime.block_on(setup_queue());
        Sut {
            runtime,
            queue,
            ids: BTreeMap::new(),
            active: BTreeSet::new(),
            in_flight: Vec::new(),
            next_priority: 0,
        }
    }

    fn apply(mut state: Sut, ref_state: &ModelState, transition: JobTransition) -> Sut {
        let runtime = state.runtime;
        match transition {
            JobTransition::Enqueue => {
                let priority = state.next_priority;
                state.next_priority += 1;
                let enqueue = state.queue.enqueue(PriorityJob { prio: priority });
                let id = runtime.block_on(enqueue).expect("enqueue");
                state.ids.insert(priority, id);
                state.active.insert(priority);
            }
            JobTransition::Dequeue => {
                let predicted = state.pending_priority();
                let dequeue = state.queue.dequeue_for("proptest-worker");
                let claimed = runtime.block_on(dequeue).expect("dequeue");
                match (predicted, claimed) {
                    (Some(priority), Some(job)) => {
                        assert_eq!(job.priority, priority, "claim follows priority DESC");
                        let id = state.ids.get(&priority).expect("known job id");
                        assert_eq!(&job.id, id, "claimed the wrong job");
                        assert!(job.lease_token.is_some(), "claim sets a lease token");
                        state.in_flight.push(job);
                    }
                    (None, None) => {}
                    (predicted, claimed) => panic!(
                        "claim mismatch: predicted {predicted:?}, got {:?}",
                        claimed.map(|job| job.priority)
                    ),
                }
            }
            JobTransition::Ack(slot) => {
                let job = state.in_flight.remove(slot);
                let token = rume_data::coordination::LeaseToken::mint(Sut::lease_token(&job));
                let ack = state.queue.ack(&job.id, &token);
                runtime.block_on(ack).expect("ack with live lease token");
                state.active.remove(&job.priority);
            }
            JobTransition::Nack(slot) => {
                let job = state.in_flight.remove(slot);
                let token = Sut::lease_token(&job);
                let nack = state.queue.nack(job, &token, Duration::ZERO);
                runtime.block_on(nack).expect("nack");
            }
            JobTransition::Defer(slot) => {
                let job = state.in_flight.remove(slot);
                let token = Sut::lease_token(&job);
                let defer = state.queue.defer(job, &token, Duration::ZERO);
                runtime.block_on(defer).expect("defer");
            }
            JobTransition::DeadLetter(slot) => {
                let job = state.in_flight.remove(slot);
                let priority = job.priority;
                let token = Sut::lease_token(&job);
                let dead = state.queue.dead_letter(job, &token, "model test".into());
                runtime.block_on(dead).expect("dead_letter");
                state.active.remove(&priority);
            }
            JobTransition::StaleAck(slot) => {
                let job = &state.in_flight[slot];
                let stale_token = rume_data::coordination::LeaseToken::mint("stale-lease-token");
                let stale = state.queue.ack(&job.id, &stale_token);
                let error = runtime.block_on(stale).expect_err("stale token rejected");
                assert!(
                    matches!(&error, JobError::Fatal(_)),
                    "expected a fatal lease error, got {error:?}"
                );
                // The live claim is untouched.
            }
        }

        let sut_in_flight: Vec<i32> = state.in_flight.iter().map(|job| job.priority).collect();
        assert_eq!(
            sut_in_flight, ref_state.in_flight,
            "in-flight set matches model"
        );
        state
    }

    fn check_invariants(state: &Sut, ref_state: &ModelState) {
        state.runtime.block_on(check_job_rows(state, ref_state));
    }
}

async fn setup_queue() -> SqliteJobQueue {
    let backend = SqliteBackend::in_memory().await.expect("in-memory sqlite");
    let queue = SqliteJobQueue::migrate_and_connect(&backend)
        .await
        .expect("jobs migrations");
    // A lease far longer than the test run keeps claims from expiring.
    queue.with_lease_duration(Duration::from_secs(3600))
}

/// Compares every persisted row against the model and checks the partition
/// invariants (`pending + in_flight + completed + dead == total enqueued`).
async fn check_job_rows(state: &Sut, ref_state: &ModelState) {
    let rows = state
        .queue
        .backend()
        .fetch_all(SELECT_JOBS, &[])
        .await
        .expect("rows");
    assert_eq!(
        rows.len(),
        ref_state.jobs.len(),
        "every enqueued job has exactly one row"
    );

    let mut rows_by_id: BTreeMap<String, RowSnapshot> = BTreeMap::new();
    for row in &rows {
        let id: String = row.get_by_index(0).expect("id");
        let status: String = row.get_by_index(1).expect("status");
        let attempt: i64 = row.get_by_index(2).expect("attempt");
        let lease: Option<String> = row.get_by_index(3).expect("lease_token");
        let worker: Option<String> = row.get_by_index(4).expect("assigned_worker");
        assert!(
            matches!(
                status.as_str(),
                "pending" | "in_flight" | "completed" | "dead_letter"
            ),
            "unexpected persisted status {status:?}"
        );
        let snapshot = RowSnapshot {
            status,
            attempt: u32::try_from(attempt).expect("attempt is non-negative"),
            lease,
            worker,
        };
        assert!(
            rows_by_id.insert(id, snapshot).is_none(),
            "job ids are unique"
        );
    }

    let mut counts = [0usize; 4]; // pending, in_flight, completed, dead
    for (priority, model_job) in &ref_state.jobs {
        let id = state.ids.get(priority).expect("SUT tracks every job id");
        let snapshot = rows_by_id
            .remove(id)
            .unwrap_or_else(|| panic!("row missing for priority {priority}"));
        let RowSnapshot {
            status,
            attempt,
            lease,
            worker,
        } = snapshot;

        assert_eq!(status, model_job.status.as_str(), "status for {priority}");
        assert_eq!(attempt, model_job.attempt, "attempt for {priority}");
        match model_job.status {
            ModelStatus::InFlight => {
                assert!(lease.is_some(), "in-flight job holds a lease token");
                assert!(worker.is_some(), "in-flight job is assigned");
            }
            ModelStatus::Pending | ModelStatus::Dead => {
                assert!(lease.is_none(), "requeued/dead job holds no lease");
                assert!(worker.is_none(), "requeued/dead job is unassigned");
            }
            // `ack` marks the row completed but keeps the historical lease
            // token/worker for audit, so they are not asserted to be cleared.
            ModelStatus::Completed => {}
        }
        counts[model_job.status.bucket()] += 1;
    }
    assert!(rows_by_id.is_empty(), "no unmodeled rows");

    assert_eq!(
        counts.iter().sum::<usize>(),
        ref_state.jobs.len(),
        "pending + in_flight + completed + dead == total enqueued"
    );
    let pending = state.queue.pending_count().await.expect("pending_count");
    assert_eq!(counts[0], pending);
    let dead = state
        .queue
        .dead_letter_count()
        .await
        .expect("dead_letter_count");
    assert_eq!(counts[3], dead);
}

fn proptest_config() -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    }
}

prop_state_machine! {
    #![proptest_config(proptest_config())]

    #[test]
    fn job_queue_lifecycle_matches_model(sequential 1..24 => JobQueueStateMachine);
}
