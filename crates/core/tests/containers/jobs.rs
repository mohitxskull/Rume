#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

#[cfg(feature = "postgres")]
use rume::coordination::LeaseToken;
#[cfg(feature = "mysql")]
use rume::jobs::MysqlJobQueue;
use rume::jobs::PostgresJobQueue;
use rume::jobs::{
    BoxFuture, Job, JobContext, JobError, JobHandler, JobQueue, JobRegistry, JobWorker, RawJob,
    RetryPolicy,
};
use rume::persistence::{DatabaseBackend, SqlDialect};
use serde::{Deserialize, Serialize};
use tokio::time::sleep;

use crate::common;

#[cfg(feature = "postgres")]
async fn start_postgres_queue() -> Arc<PostgresJobQueue> {
    let (_db_name, config) = common::containers::create_isolated_postgres_db().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("pg pool");
    Arc::new(
        PostgresJobQueue::migrate_and_connect(&rume::persistence::PostgresBackend::from_pool(pool))
            .await
            .expect("schema"),
    )
}

#[cfg(feature = "mysql")]
async fn start_mysql_queue() -> Arc<MysqlJobQueue> {
    let (_db_name, mut config) = common::containers::create_isolated_mysql_db().await;
    config.max_connections = 5;
    let backend = rume::persistence::MysqlBackend::new(&config).expect("mysql backend");
    Arc::new(MysqlJobQueue::from_migrated(backend).await.expect("schema"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SendEmailJob {
    to: String,
    subject: String,
}

impl Job for SendEmailJob {
    const NAME: &'static str = "send_email";

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::new()
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(10))
    }
}

struct SendEmailHandler {
    attempts: Arc<AtomicU32>,
    fail_until_attempt: u32,
    notify: Arc<tokio::sync::Notify>,
}

impl JobHandler<SendEmailJob> for SendEmailHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        _job: SendEmailJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            self.notify.notify_one();
            if attempt < self.fail_until_attempt {
                Err(JobError::Retryable("smtp server busy".into()))
            } else {
                Ok(())
            }
        })
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_job_success_and_retry_backoff() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();

    let attempts = Arc::new(AtomicU32::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    // Will fail on attempt 1, succeed on attempt 2
    registry.register(SendEmailHandler {
        attempts: Arc::clone(&attempts),
        fail_until_attempt: 2,
        notify: Arc::clone(&notify),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    let job_id = queue
        .enqueue(SendEmailJob {
            to: "alice@example.com".into(),
            subject: "Welcome!".into(),
        })
        .await
        .unwrap();

    assert!(!job_id.is_empty());

    // Deterministically wait for processing and retry to complete
    while attempts.load(Ordering::SeqCst) < 2 || queue.pending_count().await.unwrap() > 0 {
        notify.notified().await;
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(queue.pending_count().await.unwrap(), 0);
    assert_eq!(queue.dead_letter_count().await.unwrap(), 0);

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_job_success_and_retry_backoff() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();

    let attempts = Arc::new(AtomicU32::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    // Will fail on attempt 1, succeed on attempt 2
    registry.register(SendEmailHandler {
        attempts: Arc::clone(&attempts),
        fail_until_attempt: 2,
        notify: Arc::clone(&notify),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    let job_id = queue
        .enqueue(SendEmailJob {
            to: "alice@example.com".into(),
            subject: "Welcome!".into(),
        })
        .await
        .unwrap();

    assert!(!job_id.is_empty());

    // Deterministically wait for processing and retry to complete
    while attempts.load(Ordering::SeqCst) < 2 || queue.pending_count().await.unwrap() > 0 {
        notify.notified().await;
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(queue.pending_count().await.unwrap(), 0);
    assert_eq!(queue.dead_letter_count().await.unwrap(), 0);

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FatalFailingJob {
    reason: String,
}

impl Job for FatalFailingJob {
    const NAME: &'static str = "fatal_fail";
}

struct FatalHandler {
    notify: Arc<tokio::sync::Notify>,
}

impl JobHandler<FatalFailingJob> for FatalHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        job: FatalFailingJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        let notify = Arc::clone(&self.notify);
        Box::pin(async move {
            notify.notify_one();
            Err(JobError::Fatal(job.reason))
        })
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_fatal_failure_moves_immediately_to_dlq() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();
    let notify = Arc::new(tokio::sync::Notify::new());
    registry.register(FatalHandler {
        notify: Arc::clone(&notify),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue
        .enqueue(FatalFailingJob {
            reason: "corrupted payload schema".into(),
        })
        .await
        .unwrap();

    notify.notified().await;
    while queue.dead_letter_count().await.unwrap() == 0 {
        tokio::task::yield_now().await;
    }

    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    assert_eq!(queue.pending_count().await.unwrap(), 0);

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_fatal_failure_moves_immediately_to_dlq() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();
    let notify = Arc::new(tokio::sync::Notify::new());
    registry.register(FatalHandler {
        notify: Arc::clone(&notify),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue
        .enqueue(FatalFailingJob {
            reason: "corrupted payload schema".into(),
        })
        .await
        .unwrap();

    notify.notified().await;
    while queue.dead_letter_count().await.unwrap() == 0 {
        tokio::task::yield_now().await;
    }

    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    assert_eq!(queue.pending_count().await.unwrap(), 0);

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AlwaysFailingJob;

impl Job for AlwaysFailingJob {
    const NAME: &'static str = "always_fail";

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::new()
            .with_max_attempts(2)
            .with_initial_backoff(Duration::from_millis(5))
    }
}

struct AlwaysFailHandler {
    attempts: Arc<AtomicU32>,
    notify: Arc<tokio::sync::Notify>,
}

impl JobHandler<AlwaysFailingJob> for AlwaysFailHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        _job: AlwaysFailingJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        let attempts = Arc::clone(&self.attempts);
        let notify = Arc::clone(&self.notify);
        Box::pin(async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            notify.notify_one();
            Err(JobError::Retryable("network unreachable".into()))
        })
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_max_retries_exhausted_moves_to_dlq() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();

    let attempts = Arc::new(AtomicU32::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    registry.register(AlwaysFailHandler {
        attempts: Arc::clone(&attempts),
        notify: Arc::clone(&notify),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue.enqueue(AlwaysFailingJob).await.unwrap();

    while attempts.load(Ordering::SeqCst) < 2 {
        notify.notified().await;
    }
    while queue.dead_letter_count().await.unwrap() == 0 {
        tokio::task::yield_now().await;
    }

    // Should have attempted 2 times (max_attempts: 2)
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    assert_eq!(queue.pending_count().await.unwrap(), 0);

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_max_retries_exhausted_moves_to_dlq() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();

    let attempts = Arc::new(AtomicU32::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    registry.register(AlwaysFailHandler {
        attempts: Arc::clone(&attempts),
        notify: Arc::clone(&notify),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue.enqueue(AlwaysFailingJob).await.unwrap();

    while attempts.load(Ordering::SeqCst) < 2 {
        notify.notified().await;
    }
    while queue.dead_letter_count().await.unwrap() == 0 {
        tokio::task::yield_now().await;
    }

    // Should have attempted 2 times (max_attempts: 2)
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    assert_eq!(queue.pending_count().await.unwrap(), 0);

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SlowJob {
    duration_ms: u64,
}

impl Job for SlowJob {
    const NAME: &'static str = "slow_job";
}

struct SlowJobHandler {
    started: Arc<tokio::sync::Notify>,
    finished: Arc<AtomicU32>,
}

impl JobHandler<SlowJob> for SlowJobHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        job: SlowJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            // Intentional slow handler: the test proves graceful drain waits
            // for in-flight work, so the delay is the behavior under test.
            sleep(Duration::from_millis(job.duration_ms)).await;
            self.finished.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_worker_graceful_drain_waits_for_in_flight_jobs() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();

    let started = Arc::new(tokio::sync::Notify::new());
    let finished = Arc::new(AtomicU32::new(0));
    registry.register(SlowJobHandler {
        started: Arc::clone(&started),
        finished: Arc::clone(&finished),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    // Enqueue job that takes 80ms
    queue.enqueue(SlowJob { duration_ms: 80 }).await.unwrap();

    // Deterministically wait for job to be dequeued and actively in-flight
    started.notified().await;
    assert_eq!(finished.load(Ordering::SeqCst), 0);

    // Initiate drain: should wait for in-flight job to finish
    let drained = worker_handle.try_shutdown(Duration::from_millis(300)).await;
    assert!(drained);
    assert_eq!(finished.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_worker_graceful_drain_waits_for_in_flight_jobs() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();

    let started = Arc::new(tokio::sync::Notify::new());
    let finished = Arc::new(AtomicU32::new(0));
    registry.register(SlowJobHandler {
        started: Arc::clone(&started),
        finished: Arc::clone(&finished),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    // Enqueue job that takes 80ms
    queue.enqueue(SlowJob { duration_ms: 80 }).await.unwrap();

    // Deterministically wait for job to be dequeued and actively in-flight
    started.notified().await;
    assert_eq!(finished.load(Ordering::SeqCst), 0);

    // Initiate drain: should wait for in-flight job to finish
    let drained = worker_handle.try_shutdown(Duration::from_millis(300)).await;
    assert!(drained);
    assert_eq!(finished.load(Ordering::SeqCst), 1);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PanickingJob;

impl Job for PanickingJob {
    const NAME: &'static str = "panicking_job";
}

struct PanickingJobHandler {
    started: Arc<tokio::sync::Notify>,
}

impl JobHandler<PanickingJob> for PanickingJobHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        _job: PanickingJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            panic!("unhandled handler panic");
        })
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_worker_panic_does_not_leak_in_flight_count() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    registry.register(PanickingJobHandler {
        started: Arc::clone(&started),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue.enqueue(PanickingJob).await.unwrap();

    // Wait deterministically for worker to dequeue and panic
    started.notified().await;

    // Drain should succeed without hanging because RAII guard decremented in_flight_count.
    // Use a generous bounded wait: 200ms was too tight under loaded shared-container CI.
    let drained = worker_handle.try_shutdown(Duration::from_secs(5)).await;
    assert!(drained);

    // Durable queue invariant: panicked job must not be orphaned in 'in_flight'
    assert_eq!(
        queue.dead_letter_count().await.unwrap(),
        1,
        "panicked job must be routed to DLQ"
    );
    assert_eq!(queue.pending_count().await.unwrap(), 0);
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_worker_panic_does_not_leak_in_flight_count() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();
    let started = Arc::new(tokio::sync::Notify::new());
    registry.register(PanickingJobHandler {
        started: Arc::clone(&started),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue.enqueue(PanickingJob).await.unwrap();

    // Wait deterministically for worker to dequeue and panic
    started.notified().await;

    // Drain should succeed without hanging because RAII guard decremented in_flight_count.
    // Use a generous bounded wait: 200ms was too tight under loaded shared-container CI.
    let drained = worker_handle.try_shutdown(Duration::from_secs(5)).await;
    assert!(drained);

    // Durable queue invariant: panicked job must not be orphaned in 'in_flight'
    assert_eq!(
        queue.dead_letter_count().await.unwrap(),
        1,
        "panicked job must be routed to DLQ"
    );
    assert_eq!(queue.pending_count().await.unwrap(), 0);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TimeoutJob;

impl Job for TimeoutJob {
    const NAME: &'static str = "timeout_job";

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_millis(30))
    }

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::new().with_max_attempts(1)
    }
}

struct TimeoutJobHandler;

impl JobHandler<TimeoutJob> for TimeoutJobHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        _job: TimeoutJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            std::future::pending::<()>().await;
            Ok(())
        })
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_job_timeout_is_enforced() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();
    registry.register(TimeoutJobHandler);

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue.enqueue(TimeoutJob).await.unwrap();

    // Wait for the 30ms job timeout to trigger and the job to move to the DLQ.
    let queue_ref = &queue;
    assert!(
        common::containers::wait_until(Duration::from_secs(5), move || async move {
            queue_ref.dead_letter_count().await.unwrap() >= 1
        })
        .await,
        "timed-out job must be dead-lettered"
    );

    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_job_timeout_is_enforced() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();
    registry.register(TimeoutJobHandler);

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry));
    let mut worker_handle = worker.start();

    queue.enqueue(TimeoutJob).await.unwrap();

    // Wait for the 30ms job timeout to trigger and the job to move to the DLQ.
    let queue_ref = &queue;
    assert!(
        common::containers::wait_until(Duration::from_secs(5), move || async move {
            queue_ref.dead_letter_count().await.unwrap() >= 1
        })
        .await,
        "timed-out job must be dead-lettered"
    );

    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_worker_concurrency_is_bounded() {
    let queue = start_postgres_queue().await;

    let mut registry = JobRegistry::new();

    let concurrent_running = Arc::new(AtomicU32::new(0));
    let max_observed = Arc::new(AtomicU32::new(0));

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct BoundJob;
    impl Job for BoundJob {
        const NAME: &'static str = "bound_job";
    }

    struct BoundHandler {
        running: Arc<AtomicU32>,
        max_seen: Arc<AtomicU32>,
    }

    impl JobHandler<BoundJob> for BoundHandler {
        fn handle<'a>(
            &'a self,
            _ctx: &'a JobContext,
            _job: BoundJob,
        ) -> BoxFuture<'a, Result<(), JobError>> {
            let running = Arc::clone(&self.running);
            let max_seen = Arc::clone(&self.max_seen);
            Box::pin(async move {
                let cur = running.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(cur, Ordering::SeqCst);
                tokio::task::yield_now().await;
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    registry.register(BoundHandler {
        running: Arc::clone(&concurrent_running),
        max_seen: Arc::clone(&max_observed),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry)).with_concurrency(2);
    let mut worker_handle = worker.start();

    for _ in 0..6 {
        queue.enqueue(BoundJob).await.unwrap();
    }

    let drained = worker_handle.try_shutdown(Duration::from_millis(600)).await;
    assert!(drained);
    assert!(
        max_observed.load(Ordering::SeqCst) <= 2,
        "max concurrent observed was {}",
        max_observed.load(Ordering::SeqCst)
    );
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_worker_concurrency_is_bounded() {
    let queue = start_mysql_queue().await;

    let mut registry = JobRegistry::new();

    let concurrent_running = Arc::new(AtomicU32::new(0));
    let max_observed = Arc::new(AtomicU32::new(0));

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct BoundJob;
    impl Job for BoundJob {
        const NAME: &'static str = "bound_job";
    }

    struct BoundHandler {
        running: Arc<AtomicU32>,
        max_seen: Arc<AtomicU32>,
    }

    impl JobHandler<BoundJob> for BoundHandler {
        fn handle<'a>(
            &'a self,
            _ctx: &'a JobContext,
            _job: BoundJob,
        ) -> BoxFuture<'a, Result<(), JobError>> {
            let running = Arc::clone(&self.running);
            let max_seen = Arc::clone(&self.max_seen);
            Box::pin(async move {
                let cur = running.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen.fetch_max(cur, Ordering::SeqCst);
                tokio::task::yield_now().await;
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    registry.register(BoundHandler {
        running: Arc::clone(&concurrent_running),
        max_seen: Arc::clone(&max_observed),
    });

    let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry)).with_concurrency(2);
    let mut worker_handle = worker.start();

    for _ in 0..6 {
        queue.enqueue(BoundJob).await.unwrap();
    }

    let drained = worker_handle.try_shutdown(Duration::from_millis(600)).await;
    assert!(drained);
    assert!(
        max_observed.load(Ordering::SeqCst) <= 2,
        "max concurrent observed was {}",
        max_observed.load(Ordering::SeqCst)
    );
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MultiTenantDeduplicationJob {
    tenant: String,
    invoice_id: String,
}

impl Job for MultiTenantDeduplicationJob {
    const NAME: &'static str = "multi_tenant_dedup_job";

    fn idempotency_key(&self) -> Option<String> {
        Some(self.invoice_id.clone())
    }

    fn tenant_id(&self) -> Option<String> {
        Some(self.tenant.clone())
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_cross_tenant_job_idempotency_isolation() {
    let queue = start_postgres_queue().await;

    let job_a = MultiTenantDeduplicationJob {
        tenant: "tenant-a".into(),
        invoice_id: "inv-100".into(),
    };
    let job_b = MultiTenantDeduplicationJob {
        tenant: "tenant-b".into(),
        invoice_id: "inv-100".into(),
    };

    // Both tenants can enqueue a job with the identical idempotency key "inv-100" without collision
    let id_a = queue.enqueue(job_a.clone()).await.unwrap();
    let id_b = queue.enqueue(job_b.clone()).await.unwrap();
    assert_ne!(id_a, id_b, "different tenants must get distinct job IDs");

    // Idempotent retry within tenant-a returns the same ID
    let id_a_retry = queue.enqueue(job_a).await.unwrap();
    assert_eq!(
        id_a, id_a_retry,
        "tenant-a retry must resolve to existing job ID"
    );
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_cross_tenant_job_idempotency_isolation() {
    let queue = start_mysql_queue().await;

    let job_a = MultiTenantDeduplicationJob {
        tenant: "tenant-a".into(),
        invoice_id: "inv-100".into(),
    };
    let job_b = MultiTenantDeduplicationJob {
        tenant: "tenant-b".into(),
        invoice_id: "inv-100".into(),
    };

    // Both tenants can enqueue a job with the identical idempotency key "inv-100" without collision
    let id_a = queue.enqueue(job_a.clone()).await.unwrap();
    let id_b = queue.enqueue(job_b.clone()).await.unwrap();
    assert_ne!(id_a, id_b, "different tenants must get distinct job IDs");

    // Idempotent retry within tenant-a returns the same ID
    let id_a_retry = queue.enqueue(job_a).await.unwrap();
    assert_eq!(
        id_a, id_a_retry,
        "tenant-a retry must resolve to existing job ID"
    );
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_job_queue_skip_locked_fencing_renewal_dlq_and_purge() {
    let queue = start_postgres_queue().await;

    // SKIP LOCKED: two concurrent claims never hand out the same job.
    let id_1 = queue
        .enqueue(SendEmailJob {
            to: "a@rume.test".into(),
            subject: "one".into(),
        })
        .await
        .unwrap();
    let id_2 = queue
        .enqueue(SendEmailJob {
            to: "b@rume.test".into(),
            subject: "two".into(),
        })
        .await
        .unwrap();

    let (first, second) =
        tokio::join!(queue.dequeue_for("worker-a"), queue.dequeue_for("worker-b"),);
    let first = first.unwrap().expect("first job");
    let second = second.unwrap().expect("second job");
    assert_ne!(
        first.id, second.id,
        "SKIP LOCKED must not hand one job to two workers"
    );
    let mut claimed = vec![first.id.clone(), second.id.clone()];
    claimed.sort();
    let mut expected = vec![id_1.clone(), id_2.clone()];
    expected.sort();
    assert_eq!(claimed, expected);

    let winner = if first.id == id_1 { first } else { second };
    let token = winner.lease_token.clone().expect("lease token");

    // Fencing: a token the winner never held cannot ack, renew, or nack.
    assert!(
        queue
            .ack(&winner.id, &LeaseToken::mint("stale-token"))
            .await
            .is_err()
    );
    assert!(
        queue
            .renew_lease(
                &winner.id,
                &LeaseToken::mint("stale-token"),
                Duration::from_secs(30),
            )
            .await
            .is_err()
    );
    assert!(
        queue
            .nack(winner.clone(), "stale-token", Duration::ZERO)
            .await
            .is_err()
    );

    // Renewal extends the live lease.
    queue
        .renew_lease(&winner.id, &token, Duration::from_secs(30))
        .await
        .expect("renew live lease");

    // Dead letter, inspect, and replay.
    queue
        .dead_letter(winner.clone(), &token, "permanent failure".into())
        .await
        .expect("dead letter");
    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    let dead = queue.list_dead_letters(10).await.unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0].id, winner.id);
    queue
        .replay_dead_letter(&winner.id)
        .await
        .expect("replay dead letter");
    assert_eq!(queue.dead_letter_count().await.unwrap(), 0);
    assert_eq!(queue.pending_count().await.unwrap(), 1);

    // A completed job is purged by a zero-retention sweep.
    let job = queue
        .dequeue_for("worker-c")
        .await
        .unwrap()
        .expect("replayed job");
    queue
        .ack(&job.id, job.lease_token.as_ref().expect("token"))
        .await
        .expect("ack");
    assert!(queue.purge_completed(Duration::ZERO).await.unwrap() >= 1);

    // Oversized columns fail loudly instead of being silently truncated.
    let oversized = RawJob {
        name: "x".repeat(300),
        queue: "default".into(),
        priority: 0,
        payload: b"{}".to_vec(),
        retry_policy: RetryPolicy::default(),
        timeout: None,
        idempotency_key: None,
        tenant_id: None,
        trace_context: None,
    };
    let oversized_result = queue.enqueue_raw(oversized, Duration::ZERO).await;
    match queue.backend().dialect() {
        // Why: MySQL's `name` column is VARCHAR(255); strict mode must reject
        // the row instead of silently truncating the job type.
        SqlDialect::MySql => assert!(
            oversized_result.is_err(),
            "a 300-char job name must not be silently truncated into VARCHAR(255)"
        ),
        // Postgres stores the name as TEXT, so there is no limit to trip.
        SqlDialect::Postgres | SqlDialect::Sqlite => assert!(
            oversized_result.is_ok(),
            "a 300-char job name fits the unbounded text column"
        ),
    }
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_job_queue_skip_locked_fencing_renewal_dlq_and_purge() {
    let queue = start_mysql_queue().await;

    // SKIP LOCKED: two concurrent claims never hand out the same job.
    let id_1 = queue
        .enqueue(SendEmailJob {
            to: "a@rume.test".into(),
            subject: "one".into(),
        })
        .await
        .unwrap();
    let id_2 = queue
        .enqueue(SendEmailJob {
            to: "b@rume.test".into(),
            subject: "two".into(),
        })
        .await
        .unwrap();

    let (first, second) =
        tokio::join!(queue.dequeue_for("worker-a"), queue.dequeue_for("worker-b"),);
    let first = first.unwrap().expect("first job");
    let second = second.unwrap().expect("second job");
    assert_ne!(
        first.id, second.id,
        "SKIP LOCKED must not hand one job to two workers"
    );
    let mut claimed = vec![first.id.clone(), second.id.clone()];
    claimed.sort();
    let mut expected = vec![id_1.clone(), id_2.clone()];
    expected.sort();
    assert_eq!(claimed, expected);

    let winner = if first.id == id_1 { first } else { second };
    let token = winner.lease_token.clone().expect("lease token");

    // Fencing: a token the winner never held cannot ack, renew, or nack.
    assert!(
        queue
            .ack(&winner.id, &LeaseToken::mint("stale-token"))
            .await
            .is_err()
    );
    assert!(
        queue
            .renew_lease(
                &winner.id,
                &LeaseToken::mint("stale-token"),
                Duration::from_secs(30),
            )
            .await
            .is_err()
    );
    assert!(
        queue
            .nack(winner.clone(), "stale-token", Duration::ZERO)
            .await
            .is_err()
    );

    // Renewal extends the live lease.
    queue
        .renew_lease(&winner.id, &token, Duration::from_secs(30))
        .await
        .expect("renew live lease");

    // Dead letter, inspect, and replay.
    queue
        .dead_letter(winner.clone(), &token, "permanent failure".into())
        .await
        .expect("dead letter");
    assert_eq!(queue.dead_letter_count().await.unwrap(), 1);
    let dead = queue.list_dead_letters(10).await.unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0].id, winner.id);
    queue
        .replay_dead_letter(&winner.id)
        .await
        .expect("replay dead letter");
    assert_eq!(queue.dead_letter_count().await.unwrap(), 0);
    assert_eq!(queue.pending_count().await.unwrap(), 1);

    // A completed job is purged by a zero-retention sweep.
    let job = queue
        .dequeue_for("worker-c")
        .await
        .unwrap()
        .expect("replayed job");
    queue
        .ack(&job.id, job.lease_token.as_ref().expect("token"))
        .await
        .expect("ack");
    assert!(queue.purge_completed(Duration::ZERO).await.unwrap() >= 1);

    // Oversized columns fail loudly instead of being silently truncated.
    let oversized = RawJob {
        name: "x".repeat(300),
        queue: "default".into(),
        priority: 0,
        payload: b"{}".to_vec(),
        retry_policy: RetryPolicy::default(),
        timeout: None,
        idempotency_key: None,
        tenant_id: None,
        trace_context: None,
    };
    let oversized_result = queue.enqueue_raw(oversized, Duration::ZERO).await;
    match queue.backend().dialect() {
        // Why: MySQL's `name` column is VARCHAR(255); strict mode must reject
        // the row instead of silently truncating the job type.
        SqlDialect::MySql => assert!(
            oversized_result.is_err(),
            "a 300-char job name must not be silently truncated into VARCHAR(255)"
        ),
        // Postgres stores the name as TEXT, so there is no limit to trip.
        SqlDialect::Postgres | SqlDialect::Sqlite => assert!(
            oversized_result.is_ok(),
            "a 300-char job name fits the unbounded text column"
        ),
    }
}
