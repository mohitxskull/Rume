use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::jobs::error::JobError;
use crate::jobs::job::{BoxFuture, Job, JobContext, JobHandler, QueuedJob, RawJob};
use crate::jobs::queue::JobQueue;
use crate::jobs::worker::JobRegistry;

use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkItem {
    id: u32,
}

impl Job for WorkItem {
    const NAME: &'static str = "batch_work_item";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ThenCallback {
    label: String,
}

impl Job for ThenCallback {
    const NAME: &'static str = "batch_then_cb";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FinallyCallback {
    label: String,
}

impl Job for FinallyCallback {
    const NAME: &'static str = "batch_finally_cb";
}

struct CountingHandler(Arc<AtomicUsize>);

impl<J: Job> JobHandler<J> for CountingHandler {
    fn handle<'a>(&'a self, _ctx: &'a JobContext, _job: J) -> BoxFuture<'a, Result<(), JobError>> {
        let count = Arc::clone(&self.0);
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[tokio::test]
async fn job_batch_fires_then_and_finally_on_all_success() {
    let store = InMemoryBatchStore::new();
    let then_count = Arc::new(AtomicUsize::new(0));
    let finally_count = Arc::new(AtomicUsize::new(0));

    let mut registry = JobRegistry::new();
    registry.register::<ThenCallback, _>(CountingHandler(Arc::clone(&then_count)));
    registry.register::<FinallyCallback, _>(CountingHandler(Arc::clone(&finally_count)));

    let batch = BatchBuilder::new("all-success")
        .add_job(WorkItem { id: 1 })
        .add_job(WorkItem { id: 2 })
        .then(ThenCallback {
            label: "done".into(),
        })
        .finally(FinallyCallback {
            label: "cleanup".into(),
        })
        .create_in_store(&store)
        .await
        .expect("create batch");

    let b1 = store
        .record_job_success(&batch.id, "job-1")
        .await
        .expect("success 1");
    assert_eq!(b1.status, BatchStatus::Running);
    assert_eq!(b1.pending_jobs, 1);

    let b2 = store
        .record_job_success(&batch.id, "job-2")
        .await
        .expect("success 2");
    assert_eq!(b2.status, BatchStatus::Completed);
    assert_eq!(b2.pending_jobs, 0);

    b2.dispatch_callbacks(&store, &registry)
        .await
        .expect("dispatch callbacks");
    // Second call must be idempotent (only one worker claims callbacks).
    b2.dispatch_callbacks(&store, &registry)
        .await
        .expect("idempotent dispatch");

    assert_eq!(then_count.load(Ordering::SeqCst), 1);
    assert_eq!(finally_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn job_batch_skips_then_and_fires_finally_on_failure() {
    let store = InMemoryBatchStore::new();
    let then_count = Arc::new(AtomicUsize::new(0));
    let finally_count = Arc::new(AtomicUsize::new(0));

    let mut registry = JobRegistry::new();
    registry.register::<ThenCallback, _>(CountingHandler(Arc::clone(&then_count)));
    registry.register::<FinallyCallback, _>(CountingHandler(Arc::clone(&finally_count)));

    let batch = BatchBuilder::new("partial-failure")
        .add_job(WorkItem { id: 1 })
        .add_job(WorkItem { id: 2 })
        .then(ThenCallback {
            label: "done".into(),
        })
        .finally(FinallyCallback {
            label: "cleanup".into(),
        })
        .create_in_store(&store)
        .await
        .expect("create batch");

    let b1 = store
        .record_job_failure(&batch.id, "job-1")
        .await
        .expect("failure 1");
    assert_eq!(b1.status, BatchStatus::Running);

    let b2 = store
        .record_job_success(&batch.id, "job-2")
        .await
        .expect("success 2");
    assert_eq!(b2.status, BatchStatus::Failed);
    assert_eq!(b2.pending_jobs, 0);

    b2.dispatch_callbacks(&store, &registry)
        .await
        .expect("dispatch callbacks");

    assert_eq!(then_count.load(Ordering::SeqCst), 0);
    assert_eq!(finally_count.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_batch_store_tracks_lifecycle_and_dispatches_callbacks_to_queue() {
    let pool = rume_data::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    let queue = crate::jobs::SqliteJobQueue::connect_and_migrate(pool.clone())
        .await
        .expect("init jobs schema");
    let store =
        SqlBatchStore::from_migrated(rume_data::persistence::SqliteBackend::from_pool(pool))
            .await
            .expect("init batches schema");

    let batch = BatchBuilder::new("sql-batch")
        .add_job(WorkItem { id: 1 })
        .add_job(WorkItem { id: 2 })
        .then(ThenCallback {
            label: "sql-then".into(),
        })
        .finally(FinallyCallback {
            label: "sql-finally".into(),
        })
        .dispatch(&queue, &store)
        .await
        .expect("dispatch batch");

    assert_eq!(queue.pending_count().await.unwrap(), 2);

    let loaded = store.load_batch(&batch.id).await.unwrap().unwrap();
    assert_eq!(loaded.total_jobs, 2);
    assert_eq!(loaded.pending_jobs, 2);
    assert_eq!(loaded.status, BatchStatus::Running);

    let _ = store.record_job_success(&batch.id, "job-1").await.unwrap();
    let done = store.record_job_success(&batch.id, "job-2").await.unwrap();
    assert_eq!(done.status, BatchStatus::Completed);

    done.dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect("enqueue callbacks");
    // 2 original jobs + then + finally = 4 pending jobs
    assert_eq!(queue.pending_count().await.unwrap(), 4);
}

#[tokio::test]
async fn empty_batch_is_rejected_instead_of_hanging_in_running_state() {
    let store = InMemoryBatchStore::new();
    let err = BatchBuilder::new("empty-batch")
        .create_in_store(&store)
        .await
        .expect_err("0-job batch must not start Running with pending_jobs = 0");
    assert!(
        err.to_string().contains("0 jobs") || err.to_string().contains("at least one"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn partial_enqueue_failure_accounts_for_unenqueued_jobs_and_allows_callback_retry() {
    use std::sync::atomic::AtomicBool;

    #[derive(Debug)]
    struct FlakyQueue {
        fail_after: usize,
        enqueued: AtomicUsize,
        fail_all: AtomicBool,
    }

    impl JobQueue for FlakyQueue {
        fn dequeue_excluding(
            &self,
            worker_id: &str,
            _excluded_queues: &[String],
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            self.dequeue_for(worker_id)
        }

        fn enqueue_delayed_with_trace<J: Job>(
            &self,
            job: J,
            delay: Duration,
            trace_context: Option<String>,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            match RawJob::from_job(job, trace_context) {
                Ok(raw) => self.enqueue_raw(raw, delay),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }
        fn enqueue_raw(
            &self,
            _job: RawJob,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            Box::pin(async move {
                if self.fail_all.load(Ordering::SeqCst) {
                    return Err(JobError::Fatal("queue unavailable".into()));
                }
                let n = self.enqueued.fetch_add(1, Ordering::SeqCst);
                if n >= self.fail_after {
                    Err(JobError::Fatal("enqueue failed mid-batch".into()))
                } else {
                    Ok(format!("job-{n}"))
                }
            })
        }
        fn dequeue(&self) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }
        fn dequeue_for(
            &self,
            _worker_id: &str,
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }
        fn ack(&self, _job_id: &str, _token: &str) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn nack(
            &self,
            _job: QueuedJob,
            _token: &str,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn dead_letter(
            &self,
            _job: QueuedJob,
            _token: &str,
            _reason: String,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn reclaim_abandoned_jobs(
            &self,
            _dead_workers: &[String],
        ) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
        fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let store = InMemoryBatchStore::new();
    let queue = FlakyQueue {
        fail_after: 1,
        enqueued: AtomicUsize::new(0),
        fail_all: AtomicBool::new(false),
    };

    // 3 jobs: job 0 enqueues, job 1 fails -> jobs 1 and 2 are recorded as failed.
    let err = BatchBuilder::new("partial-enqueue")
        .add_job(WorkItem { id: 1 })
        .add_job(WorkItem { id: 2 })
        .add_job(WorkItem { id: 3 })
        .finally(FinallyCallback {
            label: "cleanup".into(),
        })
        .dispatch(&queue, &store)
        .await
        .expect_err("mid-batch enqueue failure must return Err");
    assert!(err.to_string().contains("enqueue failed mid-batch"));

    // Find the created batch and verify pending_jobs == 1, failed_jobs == 2.
    let batch = store
        .batches
        .lock()
        .unwrap()
        .values()
        .next()
        .cloned()
        .expect("batch must be persisted");
    assert_eq!(batch.pending_jobs, 1);
    assert_eq!(batch.failed_jobs, 2);
    assert_eq!(batch.status, BatchStatus::Running);

    // When the 1 enqueued job finishes, the batch transitions cleanly to Failed.
    let terminal = store
        .record_job_success(&batch.id, "job-0")
        .await
        .expect("record_job_success");
    assert_eq!(terminal.pending_jobs, 0);
    assert_eq!(terminal.status, BatchStatus::Failed);

    // Callback enqueue fails -> claim must be released so a retry succeeds.
    queue.fail_all.store(true, Ordering::SeqCst);
    let cb_err = terminal
        .dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect_err("callback enqueue must fail when queue is down");
    assert!(cb_err.to_string().contains("queue unavailable"));

    // Queue recovers; retry must re-claim and enqueue the `finally` callback.
    queue.fail_all.store(false, Ordering::SeqCst);
    queue.enqueued.store(0, Ordering::SeqCst);
    terminal
        .dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect("callback retry must succeed after claim rollback");
    assert_eq!(queue.enqueued.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn batch_callbacks_attach_deterministic_idempotency_keys() {
    #[derive(Debug, Default)]
    struct CapturingQueue {
        enqueued: Mutex<Vec<RawJob>>,
    }

    impl JobQueue for CapturingQueue {
        fn dequeue_excluding(
            &self,
            worker_id: &str,
            _excluded_queues: &[String],
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            self.dequeue_for(worker_id)
        }

        fn enqueue_delayed_with_trace<J: Job>(
            &self,
            job: J,
            delay: Duration,
            trace_context: Option<String>,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            match RawJob::from_job(job, trace_context) {
                Ok(raw) => self.enqueue_raw(raw, delay),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }
        fn enqueue_raw(
            &self,
            job: RawJob,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            Box::pin(async move {
                let mut guard = self.enqueued.lock().unwrap();
                let idx = guard.len();
                guard.push(job);
                Ok(format!("job-{idx}"))
            })
        }
        fn dequeue(&self) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }
        fn dequeue_for(
            &self,
            _worker_id: &str,
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }
        fn ack(&self, _job_id: &str, _token: &str) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn nack(
            &self,
            _job: QueuedJob,
            _token: &str,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn dead_letter(
            &self,
            _job: QueuedJob,
            _token: &str,
            _reason: String,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn reclaim_abandoned_jobs(
            &self,
            _dead_workers: &[String],
        ) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(self.enqueued.lock().unwrap().len()) })
        }
        fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let store = InMemoryBatchStore::new();
    let queue = CapturingQueue::default();

    let batch = BatchBuilder::new("idempotent-callbacks")
        .add_job(WorkItem { id: 1 })
        .then(ThenCallback {
            label: "done".into(),
        })
        .finally(FinallyCallback {
            label: "cleanup".into(),
        })
        .create_in_store(&store)
        .await
        .expect("create batch");

    let done = store
        .record_job_success(&batch.id, "job-1")
        .await
        .expect("record_job_success");
    done.dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect("dispatch callbacks");

    let jobs = queue.enqueued.lock().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0].name, ThenCallback::NAME);
    assert_eq!(
        jobs[0].idempotency_key.as_deref(),
        Some(format!("batch:{}:then", batch.id.0).as_str())
    );
    assert_eq!(jobs[1].name, FinallyCallback::NAME);
    assert_eq!(
        jobs[1].idempotency_key.as_deref(),
        Some(format!("batch:{}:finally", batch.id.0).as_str())
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_batch_deduplicates_job_outcomes_and_splits_then_finally_claims() {
    use std::sync::atomic::AtomicBool;

    #[derive(Debug)]
    struct FailFinallyOnceQueue {
        fail_finally: AtomicBool,
        enqueued_names: Mutex<Vec<String>>,
    }

    impl JobQueue for FailFinallyOnceQueue {
        fn dequeue_excluding(
            &self,
            worker_id: &str,
            _excluded_queues: &[String],
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            self.dequeue_for(worker_id)
        }

        fn enqueue_delayed_with_trace<J: Job>(
            &self,
            job: J,
            delay: Duration,
            trace_context: Option<String>,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            match RawJob::from_job(job, trace_context) {
                Ok(raw) => self.enqueue_raw(raw, delay),
                Err(err) => Box::pin(async move { Err(err) }),
            }
        }
        fn enqueue_raw(
            &self,
            job: RawJob,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            Box::pin(async move {
                if job.name == FinallyCallback::NAME
                    && self.fail_finally.swap(false, Ordering::SeqCst)
                {
                    return Err(JobError::Fatal("transient finally enqueue error".into()));
                }
                let mut guard = self.enqueued_names.lock().unwrap();
                guard.push(job.name);
                Ok(format!("job-{}", guard.len()))
            })
        }
        fn dequeue_for(
            &self,
            _worker_id: &str,
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }
        fn ack(&self, _job_id: &str, _token: &str) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn nack(
            &self,
            _job: QueuedJob,
            _token: &str,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn dead_letter(
            &self,
            _job: QueuedJob,
            _token: &str,
            _reason: String,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }
        fn reclaim_abandoned_jobs(
            &self,
            _dead_workers: &[String],
        ) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
        fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
        fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
    }

    let pool = rume_data::sql::SqlitePool::connect("sqlite::memory:")
        .await
        .expect("sqlite memory");
    let store =
        SqlBatchStore::from_migrated(rume_data::persistence::SqliteBackend::from_pool(pool))
            .await
            .expect("init batches schema");

    let batch = BatchBuilder::new("rc14-dedup-split")
        .add_job(WorkItem { id: 1 })
        .add_job(WorkItem { id: 2 })
        .then(ThenCallback {
            label: "done".into(),
        })
        .finally(FinallyCallback {
            label: "cleanup".into(),
        })
        .create_in_store(&store)
        .await
        .expect("create batch");

    // Duplicate redelivery of "job-1" in a 2-job batch MUST leave pending_jobs == 1.
    let after_first = store
        .record_job_success(&batch.id, "job-1")
        .await
        .expect("first job-1");
    assert_eq!(after_first.pending_jobs, 1);
    assert_eq!(after_first.completed_jobs, 1);
    assert_eq!(after_first.status, BatchStatus::Running);

    let after_dup = store
        .record_job_success(&batch.id, "job-1")
        .await
        .expect("duplicate job-1");
    assert_eq!(
        after_dup.pending_jobs, 1,
        "duplicate record_job_success must not decrement pending_jobs twice"
    );
    assert_eq!(after_dup.completed_jobs, 1);
    assert_eq!(after_dup.status, BatchStatus::Running);

    // Neither callback should fire while batch is still Running.
    let queue = FailFinallyOnceQueue {
        fail_finally: AtomicBool::new(true),
        enqueued_names: Mutex::new(Vec::new()),
    };
    after_dup
        .dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect("running batch dispatches nothing");
    assert!(queue.enqueued_names.lock().unwrap().is_empty());

    // Second distinct job completes the batch.
    let completed = store
        .record_job_success(&batch.id, "job-2")
        .await
        .expect("job-2");
    assert_eq!(completed.pending_jobs, 0);
    assert_eq!(completed.completed_jobs, 2);
    assert_eq!(completed.status, BatchStatus::Completed);

    // First callback dispatch: `then` succeeds, `finally` fails -> error returned,
    // `then_dispatched` stays true, `finally_dispatched` is released to false.
    let err = completed
        .dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect_err("finally failure must surface");
    assert!(err.to_string().contains("transient finally enqueue error"));
    let mid = store.load_batch(&batch.id).await.unwrap().unwrap();
    assert!(mid.then_dispatched);
    assert!(!mid.finally_dispatched);

    // Retry dispatches ONLY `finally`, NOT `then` a second time!
    completed
        .dispatch_callbacks_to_queue(&store, &queue)
        .await
        .expect("retry succeeds");
    let final_state = store.load_batch(&batch.id).await.unwrap().unwrap();
    assert!(final_state.then_dispatched);
    assert!(final_state.finally_dispatched);

    let enqueued = queue.enqueued_names.lock().unwrap().clone();
    assert_eq!(
        enqueued,
        vec![
            ThenCallback::NAME.to_string(),
            FinallyCallback::NAME.to_string()
        ],
        "retrying after `finally` failure must not re-run `then`"
    );
}
