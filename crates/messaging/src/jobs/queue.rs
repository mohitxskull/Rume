//! Job queue abstraction for persistent message brokers.

use std::fmt::Debug;
use std::time::Duration;

use crate::jobs::error::JobError;
use crate::jobs::job::{BoxFuture, Job, QueuedJob, RawJob};

/// Interface implemented by persistent message brokers and queue backends.
pub trait JobQueue: Debug + Send + Sync + 'static {
    /// Enqueues a typed job for immediate execution.
    fn enqueue<J: Job>(&self, job: J) -> BoxFuture<'_, Result<String, JobError>>
    where
        Self: Sized,
    {
        let trace = job
            .trace_context()
            .or_else(|| rume_observability::TraceContext::current().map(|tc| tc.to_string()));
        self.enqueue_delayed_with_trace(job, Duration::ZERO, trace)
    }

    /// Enqueues a typed job with an initial execution delay.
    fn enqueue_delayed<J: Job>(
        &self,
        job: J,
        delay: Duration,
    ) -> BoxFuture<'_, Result<String, JobError>>
    where
        Self: Sized,
    {
        let trace = job
            .trace_context()
            .or_else(|| rume_observability::TraceContext::current().map(|tc| tc.to_string()));
        self.enqueue_delayed_with_trace(job, delay, trace)
    }

    /// Enqueues a typed job with an initial execution delay and explicit W3C trace context.
    ///
    /// This is the canonical enqueue primitive that backends must implement.
    /// [`JobQueue::enqueue`], [`JobQueue::enqueue_delayed`], and [`JobQueue::enqueue_with_trace`]
    /// delegate strictly one-way to this method, preventing circular delegation.
    ///
    /// The `Self: Sized` bound keeps [`JobQueue`] usable as `dyn JobQueue`; object-safe
    /// callers enqueue through [`JobQueue::enqueue_raw`].
    fn enqueue_delayed_with_trace<J: Job>(
        &self,
        job: J,
        delay: Duration,
        trace_context: Option<String>,
    ) -> BoxFuture<'_, Result<String, JobError>>
    where
        Self: Sized;

    /// Enqueues a typed job for immediate execution with explicit W3C trace context.
    fn enqueue_with_trace<J: Job>(
        &self,
        job: J,
        trace_context: Option<String>,
    ) -> BoxFuture<'_, Result<String, JobError>>
    where
        Self: Sized,
    {
        self.enqueue_delayed_with_trace(job, Duration::ZERO, trace_context)
    }

    /// Enqueues a typed job inside an existing database transaction.
    ///
    /// The insert commits or rolls back with the caller's transaction. Backends
    /// without SQL transaction support return [`JobError::Unsupported`].
    fn enqueue_tx<'a, J: Job, T: rume_data::persistence::DatabaseTransaction + ?Sized>(
        &'a self,
        tx: &'a mut T,
        job: J,
    ) -> BoxFuture<'a, Result<String, JobError>>
    where
        Self: Sized,
    {
        let _ = (tx, job);
        Box::pin(async { Err(JobError::Unsupported("enqueue_tx".into())) })
    }

    /// Enqueues a pre-serialized [`RawJob`] inside an existing transaction.
    fn enqueue_raw_tx<'a, T: rume_data::persistence::DatabaseTransaction + ?Sized>(
        &'a self,
        tx: &'a mut T,
        job: RawJob,
        delay: Duration,
    ) -> BoxFuture<'a, Result<String, JobError>>
    where
        Self: Sized,
    {
        let _ = (tx, job, delay);
        Box::pin(async { Err(JobError::Unsupported("enqueue_raw_tx".into())) })
    }

    /// Enqueues a pre-serialized [`RawJob`] with an initial execution delay.
    ///
    /// Used by [`crate::jobs::batch::BatchBuilder`] and callback dispatchers where the
    /// concrete `J: Job` type has already been erased.
    fn enqueue_raw(
        &self,
        _job: RawJob,
        _delay: Duration,
    ) -> BoxFuture<'_, Result<String, JobError>> {
        Box::pin(async {
            Err(JobError::Unsupported(
                "enqueue_raw not supported by this queue backend".into(),
            ))
        })
    }

    /// Dequeues the next available job, recording the worker identifier that claimed it.
    fn dequeue_for(&self, worker_id: &str) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>>;

    /// Dequeues the next available job from the specified named queues (or all queues if `None`).
    ///
    /// Defaults to delegating to [`JobQueue::dequeue_for`] for backward compatibility.
    fn dequeue_from(
        &self,
        worker_id: &str,
        _queues: Option<&[&str]>,
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        self.dequeue_for(worker_id)
    }

    /// Dequeues the next available job from any queue NOT in `excluded_queues`.
    ///
    /// Used when polling all queues (`queues == None`) while one or more queues have
    /// reached their per-queue concurrency cap, so saturated high-priority queues cannot
    /// starve other queues or churn DB deferrals (`RC-30`).
    fn dequeue_excluding(
        &self,
        worker_id: &str,
        excluded_queues: &[String],
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>>;

    /// Dequeues the next available job whose `available_at` time has passed.
    ///
    /// Delegates to [`JobQueue::dequeue_for`] with an anonymous worker identifier.
    fn dequeue(&self) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        self.dequeue_for("anonymous")
    }

    /// Reclaims jobs belonging to dead workers, returning them to the pending queue.
    fn reclaim_abandoned_jobs(
        &self,
        dead_workers: &[String],
    ) -> BoxFuture<'_, Result<usize, JobError>>;

    /// Returns `true` if any `in_flight` job is still assigned to one of `worker_ids`
    /// (including rows locked by concurrent transactions that `FOR UPDATE SKIP LOCKED`
    /// could not reclaim yet).
    ///
    /// Defaults to `Ok(false)` for queues whose `reclaim_abandoned_jobs` does not skip
    /// locked rows.
    fn has_in_flight_jobs_for_workers(
        &self,
        _worker_ids: &[String],
    ) -> BoxFuture<'_, Result<bool, JobError>> {
        Box::pin(async { Ok(false) })
    }

    /// Acknowledges successful execution, transitioning the job to completed status.
    fn ack(
        &self,
        job_id: &str,
        lease_token: &rume_data::coordination::LeaseToken,
    ) -> BoxFuture<'_, Result<(), JobError>>;

    /// Re-queues a failed job after a backoff delay, fenced by worker lease token.
    fn nack(
        &self,
        job: QueuedJob,
        lease_token: &str,
        delay: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>>;

    /// Re-queues a job that could not be executed (for example, deferred due to an
    /// in-progress idempotency lock) without consuming a retry attempt, fenced by
    /// worker lease token.
    ///
    /// Backends that increment `attempt` on claim should decrement `attempt` (clamped
    /// at `0`) so the next claim restores the same attempt number. The default
    /// implementation delegates to [`JobQueue::nack`].
    fn defer(
        &self,
        job: QueuedJob,
        lease_token: &str,
        delay: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        self.nack(job, lease_token, delay)
    }

    /// Moves a permanently failed job to the dead-letter queue (DLQ), fenced by worker lease token.
    fn dead_letter(
        &self,
        job: QueuedJob,
        lease_token: &str,
        reason: String,
    ) -> BoxFuture<'_, Result<(), JobError>>;

    /// Extends the exclusive claim lease of an actively running job.
    ///
    /// The default implementation returns `Err(JobError::Unsupported)` to prevent
    /// backends from silently appearing lease-renewal-capable when they do not implement it.
    /// Backends that support renewal must override this method.
    fn renew_lease(
        &self,
        job_id: &str,
        _lease_token: &rume_data::coordination::LeaseToken,
        _extension: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let id = job_id.to_string();
        Box::pin(async move {
            Err(JobError::Unsupported(format!(
                "lease renewal not supported by this queue backend (job_id={id})"
            )))
        })
    }

    /// Returns the number of currently pending jobs in the queue.
    fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>>;

    /// Returns the number of jobs in the dead-letter queue.
    fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>>;

    /// Lists up to `limit` dead-lettered jobs for administrative inspection.
    fn list_dead_letters(&self, _limit: usize) -> BoxFuture<'_, Result<Vec<QueuedJob>, JobError>> {
        Box::pin(async move {
            Err(JobError::Unsupported(
                "list_dead_letters not supported by this queue backend".into(),
            ))
        })
    }

    /// Purges completed jobs that finished before the specified retention window, updating status to `'purged'`.
    ///
    /// The default implementation returns `Ok(0)`. Backends supporting retention sweeps override this method.
    fn purge_completed(&self, _retention: Duration) -> BoxFuture<'_, Result<u64, JobError>> {
        Box::pin(async { Ok(0) })
    }

    /// Replays a dead-lettered job by resetting its status back to `pending`.
    fn replay_dead_letter(&self, job_id: &str) -> BoxFuture<'_, Result<(), JobError>> {
        let id = job_id.to_string();
        Box::pin(async move {
            Err(JobError::Unsupported(format!(
                "replay_dead_letter not supported by this queue backend (job_id={id})"
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize)]
    struct DummyJob {
        val: u32,
    }

    impl Job for DummyJob {
        const NAME: &'static str = "dummy";
    }

    #[derive(Debug)]
    struct RecordedJob {
        name: String,
        delay: Duration,
        trace: Option<String>,
    }

    #[derive(Debug, Default)]
    struct MinimalQueue {
        recorded: std::sync::Arc<std::sync::Mutex<Vec<RecordedJob>>>,
    }

    impl JobQueue for MinimalQueue {
        fn dequeue_excluding(
            &self,
            worker_id: &str,
            _excluded_queues: &[String],
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            self.dequeue_for(worker_id)
        }

        fn enqueue_delayed_with_trace<J: Job>(
            &self,
            _job: J,
            delay: Duration,
            trace_context: Option<String>,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            let mut list = self.recorded.lock().unwrap();
            list.push(RecordedJob {
                name: J::NAME.to_string(),
                delay,
                trace: trace_context,
            });
            Box::pin(async move { Ok("custom-id-123".to_string()) })
        }

        fn dequeue_for(
            &self,
            _worker_id: &str,
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async move { Ok(None) })
        }

        fn reclaim_abandoned_jobs(
            &self,
            _dead_workers: &[String],
        ) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async move { Ok(0) })
        }

        fn renew_lease(
            &self,
            _job_id: &str,
            _lease_token: &rume_data::coordination::LeaseToken,
            _extension: Duration,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async move { Ok(()) })
        }

        fn ack(
            &self,
            _job_id: &str,
            _lease_token: &rume_data::coordination::LeaseToken,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async move { Ok(()) })
        }

        fn nack(
            &self,
            _job: QueuedJob,
            _worker_id: &str,
            _backoff: Duration,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async move { Ok(()) })
        }

        fn dead_letter(
            &self,
            _job: QueuedJob,
            _worker_id: &str,
            _reason: String,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async move { Ok(()) })
        }

        fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async move { Ok(0) })
        }

        fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async move { Ok(0) })
        }
    }

    #[tokio::test]
    async fn test_minimal_job_queue_one_way_delegation_no_recursion() {
        let q = MinimalQueue::default();
        let id1 = q
            .enqueue(DummyJob { val: 1 })
            .await
            .expect("enqueue succeeds");
        assert_eq!(id1, "custom-id-123");

        let id2 = q
            .enqueue_delayed(DummyJob { val: 2 }, Duration::from_millis(50))
            .await
            .expect("enqueue_delayed succeeds");
        assert_eq!(id2, "custom-id-123");

        let id3 = q
            .enqueue_with_trace(DummyJob { val: 3 }, Some("trace-xyz".into()))
            .await
            .expect("enqueue_with_trace succeeds");
        assert_eq!(id3, "custom-id-123");

        let list = q.recorded.lock().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].name, "dummy");
        assert_eq!(list[0].delay, Duration::ZERO);
        assert_eq!(list[1].delay, Duration::from_millis(50));
        assert_eq!(list[2].trace.as_deref(), Some("trace-xyz"));
    }
}
