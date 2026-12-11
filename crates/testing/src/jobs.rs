//! In-memory job queue test double with assertion harness.

use std::fmt::Debug;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rume_foundation::time::monotonic_now;
use uuid::Uuid;

use rume_messaging::jobs::JobRegistry;
use rume_messaging::jobs::error::JobError;
use rume_messaging::jobs::job::{BoxFuture, Job, QueuedJob, RawJob};
use rume_messaging::jobs::queue::JobQueue;

/// An in-memory test double for [`JobQueue`].
///
/// The active queue and the enqueue history are separate: acknowledging a job
/// removes it from the active queue but keeps it visible to
/// [`TestJobQueue::assert_enqueued`].
#[derive(Clone, Default)]
pub struct TestJobQueue {
    jobs: Arc<RwLock<Vec<QueuedJob>>>,
    history: Arc<RwLock<Vec<QueuedJob>>>,
    acknowledged: Arc<RwLock<Vec<String>>>,
    dead_letters: Arc<RwLock<Vec<(QueuedJob, String)>>>,
}

impl Debug for TestJobQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let active = self.jobs.read().map(|j| j.len()).unwrap_or(0);
        let history = self.history.read().map(|j| j.len()).unwrap_or(0);
        f.debug_struct("TestJobQueue")
            .field("active_jobs", &active)
            .field("enqueued_jobs", &history)
            .finish()
    }
}

impl TestJobQueue {
    /// Creates a new empty test job queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Asserts that at least one job of type `J` was enqueued, returning deserialized instances.
    pub fn assert_enqueued<J: Job>(&self) -> Vec<J> {
        let jobs = self.enqueued::<J>();
        assert!(
            !jobs.is_empty(),
            "expected at least one job '{}' to be enqueued, but none were recorded",
            J::NAME
        );
        jobs
    }

    /// Asserts that exactly `expected` jobs of type `J` were enqueued.
    pub fn assert_enqueued_count<J: Job>(&self, expected: usize) {
        let count = self.enqueued::<J>().len();
        assert_eq!(
            count,
            expected,
            "expected {} jobs of type '{}', but found {}",
            expected,
            J::NAME,
            count
        );
    }

    /// Asserts that no job of type `J` was enqueued.
    pub fn assert_not_enqueued<J: Job>(&self) {
        let count = self.enqueued::<J>().len();
        assert_eq!(
            count,
            0,
            "expected no jobs of type '{}', found {count}",
            J::NAME
        );
    }

    /// Asserts that nothing at all was enqueued.
    pub fn assert_nothing_enqueued(&self) {
        let count = self.history.read().map(|j| j.len()).unwrap_or(0);
        assert_eq!(count, 0, "expected an empty queue, found {count} jobs");
    }

    /// Returns whether any jobs of type `J` have been enqueued.
    pub fn has_enqueued<J: Job>(&self) -> bool {
        !self.enqueued::<J>().is_empty()
    }

    /// Deserializes and returns all enqueued jobs of type `J` (including acknowledged ones).
    pub fn enqueued<J: Job>(&self) -> Vec<J> {
        if let Ok(jobs) = self.history.read() {
            jobs.iter()
                .filter(|q| q.name == J::NAME)
                .filter_map(|q| serde_json::from_slice::<J>(&q.payload).ok())
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Returns the raw enqueue history.
    pub fn enqueued_jobs(&self) -> Vec<QueuedJob> {
        self.history.read().map(|j| j.clone()).unwrap_or_default()
    }

    /// Asserts at least one job of type `J` was acknowledged.
    pub fn assert_acked<J: Job>(&self) {
        let ids = self
            .acknowledged
            .read()
            .map(|a| a.clone())
            .unwrap_or_default();
        let history = self.history.read().map(|h| h.clone()).unwrap_or_default();
        assert!(
            history
                .iter()
                .any(|job| job.name == J::NAME && ids.contains(&job.id)),
            "expected a job of type '{}' to be acknowledged, acked: {ids:?}",
            J::NAME
        );
    }

    /// Asserts at least one job of type `J` was dead-lettered.
    pub fn assert_dead_lettered<J: Job>(&self, reason_contains: &str) {
        let dead = self
            .dead_letters
            .read()
            .map(|d| d.clone())
            .unwrap_or_default();
        assert!(
            dead.iter()
                .any(|(job, reason)| job.name == J::NAME && reason.contains(reason_contains)),
            "expected a dead-lettered '{}' job with reason containing {reason_contains:?}, got {dead:?}",
            J::NAME
        );
    }

    /// Clears all recorded jobs, history, acknowledgments and dead letters.
    pub fn clear(&self) {
        if let Ok(mut j) = self.jobs.write() {
            j.clear();
        }
        if let Ok(mut j) = self.history.write() {
            j.clear();
        }
        if let Ok(mut a) = self.acknowledged.write() {
            a.clear();
        }
        if let Ok(mut d) = self.dead_letters.write() {
            d.clear();
        }
    }

    /// Drains the queue, dispatching every job through `registry`.
    ///
    /// Successful jobs are acknowledged; failures are dead-lettered with the
    /// error text as the reason.
    pub async fn drain(&self, registry: &JobRegistry) {
        while let Some(job) = self.dequeue_for("test-drain").await.expect("dequeue") {
            let token = job
                .lease_token
                .clone()
                .unwrap_or_else(|| rume_data::coordination::LeaseToken::mint(String::new()));
            match registry.dispatch(&job).await {
                Ok(()) => self.ack(&job.id, &token).await.expect("ack"),
                Err(err) => self
                    .dead_letter(job, &token, err.to_string())
                    .await
                    .expect("dead letter"),
            }
        }
    }

    fn push(&self, job: QueuedJob) -> String {
        let id = job.id.clone();
        if let Ok(mut history) = self.history.write() {
            history.push(job.clone());
        }
        if let Ok(mut jobs) = self.jobs.write() {
            jobs.push(job);
        }
        id
    }

    fn claim_jobs(
        &self,
        worker_id: String,
        include: Option<Vec<String>>,
        exclude: Vec<String>,
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        Box::pin(async move {
            let mut lock = self
                .jobs
                .write()
                .map_err(|e| JobError::Fatal(e.to_string()))?;
            let now = monotonic_now();
            let mut best: Option<usize> = None;
            for (index, job) in lock.iter().enumerate() {
                if let Some(include) = &include
                    && !include.contains(&job.queue)
                {
                    continue;
                }
                if exclude.contains(&job.queue) {
                    continue;
                }
                let lease_expired = job.assigned_worker.is_some() && now >= job.available_at;
                let ready = job.available_delay().is_zero()
                    && (job.assigned_worker.is_none() || lease_expired);
                if !ready {
                    continue;
                }
                if best.is_none_or(|best| job.priority > lock[best].priority) {
                    best = Some(index);
                }
            }
            let Some(index) = best else {
                return Ok(None);
            };
            let job = &mut lock[index];
            job.assigned_worker = Some(worker_id);
            job.lease_token = Some(rume_data::coordination::LeaseToken::mint(
                Uuid::new_v4().to_string(),
            ));
            job.attempt += 1;
            job.available_at = now + job.lease_duration;
            Ok(Some(job.clone()))
        })
    }

    fn validate_lease(jobs: &[QueuedJob], job_id: &str, lease_token: &str) -> Result<(), JobError> {
        let job = jobs
            .iter()
            .find(|job| job.id == job_id)
            .ok_or_else(|| JobError::Fatal(format!("unknown job '{job_id}'")))?;
        if job.lease_token.as_deref() != Some(lease_token) {
            return Err(JobError::Fatal(format!(
                "lease token mismatch for job '{job_id}'"
            )));
        }
        Ok(())
    }
}

impl JobQueue for TestJobQueue {
    fn enqueue_delayed_with_trace<J: Job>(
        &self,
        job: J,
        delay: Duration,
        trace_context: Option<String>,
    ) -> BoxFuture<'_, Result<String, JobError>> {
        let raw = match RawJob::from_job(job, trace_context) {
            Ok(raw) => raw,
            Err(err) => return Box::pin(async move { Err(err) }),
        };
        self.enqueue_raw(raw, delay)
    }

    fn enqueue_raw(&self, job: RawJob, delay: Duration) -> BoxFuture<'_, Result<String, JobError>> {
        Box::pin(async move {
            // Idempotency: a repeated key returns the original job id.
            if let Some(key) = &job.idempotency_key
                && let Ok(history) = self.history.read()
                && let Some(existing) = history
                    .iter()
                    .find(|queued| queued.idempotency_key.as_deref() == Some(key))
            {
                return Ok(existing.id.clone());
            }

            let queued = QueuedJob {
                id: Uuid::new_v4().to_string(),
                name: job.name,
                queue: job.queue,
                priority: job.priority,
                payload: job.payload,
                attempt: 0,
                retry_policy: job.retry_policy,
                timeout: job.timeout,
                idempotency_key: job.idempotency_key,
                tenant_id: job.tenant_id,
                assigned_worker: None,
                lease_token: None,
                available_at: monotonic_now() + delay,
                lease_duration: Duration::from_secs(60),
                trace_context: job.trace_context,
            };
            Ok(self.push(queued))
        })
    }

    fn dequeue_for(&self, worker_id: &str) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        self.dequeue_from(worker_id, None)
    }

    fn dequeue_from(
        &self,
        worker_id: &str,
        queues: Option<&[&str]>,
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        let include = queues.map(|queues| queues.iter().map(|q| (*q).to_owned()).collect());
        self.claim_jobs(worker_id.to_owned(), include, Vec::new())
    }

    fn dequeue_excluding(
        &self,
        worker_id: &str,
        excluded_queues: &[String],
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        self.claim_jobs(worker_id.to_owned(), None, excluded_queues.to_vec())
    }

    fn reclaim_abandoned_jobs(
        &self,
        dead_workers: &[String],
    ) -> BoxFuture<'_, Result<usize, JobError>> {
        let workers = dead_workers.to_vec();
        Box::pin(async move {
            let mut lock = self
                .jobs
                .write()
                .map_err(|e| JobError::Fatal(e.to_string()))?;
            let mut count = 0;
            for job in lock.iter_mut() {
                if job
                    .assigned_worker
                    .as_ref()
                    .is_some_and(|worker| workers.contains(worker))
                {
                    job.assigned_worker = None;
                    job.lease_token = None;
                    job.available_at = monotonic_now();
                    count += 1;
                }
            }
            Ok(count)
        })
    }

    fn ack(
        &self,
        job_id: &str,
        lease_token: &rume_data::coordination::LeaseToken,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let id = job_id.to_string();
        let token = lease_token.as_str().to_string();
        Box::pin(async move {
            {
                let lock = self
                    .jobs
                    .read()
                    .map_err(|e| JobError::Fatal(e.to_string()))?;
                Self::validate_lease(&lock, &id, &token)?;
            }
            if let Ok(mut acked) = self.acknowledged.write() {
                acked.push(id.clone());
            }
            if let Ok(mut lock) = self.jobs.write() {
                lock.retain(|job| job.id != id);
            }
            Ok(())
        })
    }

    fn nack(
        &self,
        job: QueuedJob,
        lease_token: &str,
        delay: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let token = lease_token.to_string();
        Box::pin(async move {
            let mut lock = self
                .jobs
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            Self::validate_lease(&lock, &job.id, &token)?;
            if let Some(existing) = lock.iter_mut().find(|queued| queued.id == job.id) {
                existing.assigned_worker = None;
                existing.lease_token = None;
                existing.available_at = monotonic_now() + delay;
            }
            Ok(())
        })
    }

    fn defer(
        &self,
        job: QueuedJob,
        lease_token: &str,
        delay: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        self.nack(job, lease_token, delay)
    }

    fn renew_lease(
        &self,
        job_id: &str,
        lease_token: &rume_data::coordination::LeaseToken,
        extension: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let id = job_id.to_string();
        let token = lease_token.as_str().to_string();
        Box::pin(async move {
            let mut lock = self
                .jobs
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            Self::validate_lease(&lock, &id, &token)?;
            if let Some(job) = lock.iter_mut().find(|job| job.id == id) {
                job.available_at = monotonic_now() + extension;
            }
            Ok(())
        })
    }

    fn dead_letter(
        &self,
        job: QueuedJob,
        lease_token: &str,
        reason: String,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let token = lease_token.to_string();
        Box::pin(async move {
            {
                let lock = self
                    .jobs
                    .read()
                    .map_err(|e| JobError::Fatal(e.to_string()))?;
                Self::validate_lease(&lock, &job.id, &token)?;
            }
            if let Ok(mut dead) = self.dead_letters.write() {
                dead.push((job.clone(), reason));
            }
            if let Ok(mut lock) = self.jobs.write() {
                lock.retain(|queued| queued.id != job.id);
            }
            Ok(())
        })
    }

    fn list_dead_letters(&self, limit: usize) -> BoxFuture<'_, Result<Vec<QueuedJob>, JobError>> {
        let jobs = self
            .dead_letters
            .read()
            .map(|dead| {
                dead.iter()
                    .take(limit)
                    .map(|(job, _)| job.clone())
                    .collect()
            })
            .unwrap_or_default();
        Box::pin(async move { Ok(jobs) })
    }

    fn replay_dead_letter(&self, job_id: &str) -> BoxFuture<'_, Result<(), JobError>> {
        let id = job_id.to_string();
        Box::pin(async move {
            let mut dead = self
                .dead_letters
                .write()
                .map_err(|e| JobError::Fatal(e.to_string()))?;
            let index = dead
                .iter()
                .position(|(job, _)| job.id == id)
                .ok_or_else(|| JobError::Fatal(format!("unknown dead letter '{id}'")))?;
            let (mut job, _) = dead.remove(index);
            drop(dead);
            job.assigned_worker = None;
            job.lease_token = None;
            job.available_at = monotonic_now();
            if let Ok(mut jobs) = self.jobs.write() {
                jobs.push(job);
            }
            Ok(())
        })
    }

    fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
        let count = self.jobs.read().map(|j| j.len()).unwrap_or(0);
        Box::pin(async move { Ok(count) })
    }

    fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
        let count = self.dead_letters.read().map(|d| d.len()).unwrap_or(0);
        Box::pin(async move { Ok(count) })
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct EmailJob {
        to: String,
        body: String,
    }

    impl Job for EmailJob {
        const NAME: &'static str = "send_email";
    }

    fn email(to: &str) -> EmailJob {
        EmailJob {
            to: to.into(),
            body: "hello world".into(),
        }
    }

    #[tokio::test]
    async fn test_job_queue_assert_enqueued() {
        let queue = TestJobQueue::new();
        let job_id = queue.enqueue(email("test@example.com")).await.unwrap();
        assert!(!job_id.is_empty());

        assert!(queue.has_enqueued::<EmailJob>());
        queue.assert_enqueued_count::<EmailJob>(1);
        let jobs = queue.assert_enqueued::<EmailJob>();
        assert_eq!(jobs[0].to, "test@example.com");

        queue.clear();
        assert!(!queue.has_enqueued::<EmailJob>());
        queue.assert_nothing_enqueued();
    }

    #[tokio::test]
    async fn deferred_job_becomes_available_after_advancing_the_test_clock() {
        use std::sync::Arc;

        use rume_foundation::time::{TestClock, scope};

        let clock = Arc::new(TestClock::frozen_at(rume_foundation::time::now()));
        scope(clock.clone(), async {
            let queue = TestJobQueue::new();
            queue
                .enqueue_delayed(email("later@example.com"), Duration::from_secs(30))
                .await
                .expect("enqueue delayed job");

            assert!(
                queue.dequeue_for("worker").await.unwrap().is_none(),
                "deferred job must not be claimable before its delay elapses"
            );

            clock.advance(Duration::from_secs(10));
            assert!(
                queue.dequeue_for("worker").await.unwrap().is_none(),
                "a partial advance must not make the job available"
            );

            clock.advance(Duration::from_secs(20));
            let job = queue
                .dequeue_for("worker")
                .await
                .unwrap()
                .expect("job must be claimable once the test clock passes available_at");
            assert_eq!(job.name, EmailJob::NAME);
            assert_eq!(job.assigned_worker.as_deref(), Some("worker"));
            assert!(job.lease_token.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn history_survives_ack_and_lease_tokens_fence_writes() {
        let queue = TestJobQueue::new();
        queue.enqueue(email("a@example.com")).await.unwrap();
        let job = queue.dequeue_for("worker").await.unwrap().expect("job");
        let token = job.lease_token.clone().expect("lease token");

        let stale = rume_data::coordination::LeaseToken::mint("stale-token");
        queue
            .ack(&job.id, &stale)
            .await
            .expect_err("stale lease must be rejected");
        queue.ack(&job.id, &token).await.expect("ack");
        queue.assert_acked::<EmailJob>();
        // Ack removed it from the active queue but not from history.
        queue.assert_enqueued::<EmailJob>();
        assert_eq!(queue.pending_count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn priority_and_idempotency_are_honored() {
        let queue = TestJobQueue::new();
        let low = RawJob {
            name: EmailJob::NAME.into(),
            queue: "default".into(),
            priority: 1,
            payload: serde_json::to_vec(&email("low@example.com")).unwrap(),
            retry_policy: Default::default(),
            timeout: None,
            idempotency_key: Some("low".into()),
            tenant_id: None,
            trace_context: None,
        };
        let high = RawJob {
            priority: 10,
            idempotency_key: Some("high".into()),
            ..low.clone()
        };
        queue
            .enqueue_raw(low.clone(), Duration::ZERO)
            .await
            .unwrap();
        queue.enqueue_raw(high, Duration::ZERO).await.unwrap();
        // Duplicate idempotency key returns the original id and adds nothing.
        let first_id = queue.enqueue_raw(low, Duration::ZERO).await.unwrap();
        assert_eq!(queue.enqueued_jobs().len(), 2);
        assert_eq!(queue.enqueued_jobs()[0].id, first_id);

        let claimed = queue.dequeue_for("worker").await.unwrap().expect("job");
        assert_eq!(claimed.priority, 10);
    }

    #[tokio::test]
    async fn dead_letters_can_be_listed_and_replayed() {
        let queue = TestJobQueue::new();
        queue.enqueue(email("dead@example.com")).await.unwrap();
        let job = queue.dequeue_for("worker").await.unwrap().expect("job");
        let token = job.lease_token.clone().unwrap();
        queue
            .dead_letter(job.clone(), &token, "boom".into())
            .await
            .unwrap();

        queue.assert_dead_lettered::<EmailJob>("boom");
        assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
        let dead = queue.list_dead_letters(10).await.unwrap();
        assert_eq!(dead[0].id, job.id);

        queue.replay_dead_letter(&job.id).await.unwrap();
        assert_eq!(queue.dead_letter_count().await.unwrap(), 0);
        assert!(queue.dequeue_for("worker").await.unwrap().is_some());
    }
}
