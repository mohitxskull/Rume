#![cfg(all(feature = "postgres", feature = "redis"))]

use std::sync::Arc;
use std::time::Duration;

use rume::jobs::{
    HeartbeatRegistry, JobQueue, PostgresJobQueue, RedisHeartbeatRegistry, RedisIdempotencyStore,
};

use rume::persistence::DatabaseBackend;

use crate::common;

async fn start_redis_pool() -> rume::redis::RedisPool {
    let pool = common::containers::create_isolated_redis_pool().await;
    rume::redis::RedisPool::new(pool)
}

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

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IdempotentPaymentJob {
    payment_id: String,
    amount: u64,
}

impl rume::jobs::Job for IdempotentPaymentJob {
    const NAME: &'static str = "idempotent_payment";

    fn idempotency_key(&self) -> Option<String> {
        Some(format!("pay:{}", self.payment_id))
    }
}

struct PaymentHandler {
    executed: std::sync::Arc<std::sync::atomic::AtomicU32>,
    notify: std::sync::Arc<tokio::sync::Notify>,
}

impl rume::jobs::JobHandler<IdempotentPaymentJob> for PaymentHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a rume::jobs::JobContext,
        _job: IdempotentPaymentJob,
    ) -> rume::jobs::BoxFuture<'a, Result<(), rume::jobs::JobError>> {
        let executed = std::sync::Arc::clone(&self.executed);
        let notify = std::sync::Arc::clone(&self.notify);
        Box::pin(async move {
            executed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            notify.notify_one();
            Ok(())
        })
    }
}

#[tokio::test]
async fn test_worker_idempotency_deduplication() {
    let queue = start_postgres_queue().await;
    let redis_pool = start_redis_pool().await;
    let idempotency_store = Arc::new(
        RedisIdempotencyStore::new(redis_pool).with_namespace(
            rume::redis::RedisNamespace::new(format!(
                "test:idemp:{}",
                uuid::Uuid::new_v4().simple()
            ))
            .expect("valid namespace"),
        ),
    );

    let mut registry = rume::jobs::JobRegistry::new();
    let executed_counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());

    registry.register(PaymentHandler {
        executed: std::sync::Arc::clone(&executed_counter),
        notify: std::sync::Arc::clone(&notify),
    });

    let worker =
        rume::jobs::JobWorker::new(std::sync::Arc::clone(&queue), std::sync::Arc::new(registry))
            .with_idempotency_store(idempotency_store);
    let mut worker_handle = worker.start();

    // Enqueue job with same idempotency key twice
    queue
        .enqueue(IdempotentPaymentJob {
            payment_id: "tx_1001".into(),
            amount: 500,
        })
        .await
        .unwrap();

    // Deterministically wait for first execution
    notify.notified().await;
    assert_eq!(
        executed_counter.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // Enqueue second job with identical idempotency key
    queue
        .enqueue(IdempotentPaymentJob {
            payment_id: "tx_1001".into(),
            amount: 500,
        })
        .await
        .unwrap();

    // Yield to let worker process duplicate check
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    // Execution count must remain 1!
    assert_eq!(
        executed_counter.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    let _ = worker_handle.try_shutdown(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn test_worker_heartbeat_and_abandoned_job_recovery() {
    let queue = start_postgres_queue().await;
    let redis_pool = start_redis_pool().await;
    let heartbeats: Arc<dyn HeartbeatRegistry> = Arc::new(
        RedisHeartbeatRegistry::new(redis_pool).with_namespace(
            rume::redis::RedisNamespace::new(format!("test:heartbeats:{}", uuid::Uuid::new_v4()))
                .expect("valid heartbeat namespace"),
        ),
    );
    let mut registry = rume::jobs::JobRegistry::new();
    let executed_counter = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());

    registry.register(PaymentHandler {
        executed: std::sync::Arc::clone(&executed_counter),
        notify: std::sync::Arc::clone(&notify),
    });
    let registry = Arc::new(registry);

    // Simulate an abandoned job belonging to a crashed worker
    heartbeats
        .record_heartbeat("crashed-worker-99", Duration::from_millis(50))
        .await
        .unwrap();

    // Enqueue and claim a job under crashed-worker-99 BEFORE starting active worker
    queue
        .enqueue(IdempotentPaymentJob {
            payment_id: "tx_abandoned".into(),
            amount: 100,
        })
        .await
        .unwrap();
    let claimed = queue.dequeue_for("crashed-worker-99").await.unwrap();
    assert!(
        claimed.is_some(),
        "fixture job claimed under crashed worker"
    );
    assert_eq!(queue.pending_count().await.unwrap(), 0);

    // The crashed worker's job lease would otherwise stay valid for 60s; expire
    // it deterministically instead of waiting or using a short lease.
    queue
        .backend()
        .execute_params(
            "UPDATE rume_jobs SET lease_expires_at = 0 WHERE assigned_worker = $1",
            &[rume::persistence::DbValue::Text("crashed-worker-99".into())],
        )
        .await
        .expect("expire crashed worker lease");

    // Wait for crashed-worker-99's 50ms heartbeat TTL to expire by polling.
    let heartbeats_ref = &heartbeats;
    let expired = common::containers::wait_until(Duration::from_secs(2), move || async move {
        !heartbeats_ref.is_alive("crashed-worker-99").await.unwrap()
    })
    .await;
    assert!(expired, "crashed worker heartbeat must expire");
    assert!(!heartbeats.is_alive("crashed-worker-99").await.unwrap());

    // Worker 1 starts with heartbeat and abandoned recovery
    let worker1 = rume::jobs::JobWorker::new(Arc::clone(&queue), registry)
        .with_worker_id("worker-active-1")
        .with_heartbeat(
            Arc::clone(&heartbeats),
            Duration::from_millis(400),
            Duration::from_millis(100),
        )
        .with_abandoned_recovery(Duration::from_millis(100));
    let mut worker1_handle = worker1.start();

    // Verify worker 1 registered heartbeat
    let heartbeats_ref = &heartbeats;
    assert!(
        common::containers::wait_until(Duration::from_secs(2), move || async move {
            heartbeats_ref.is_alive("worker-active-1").await.unwrap()
        })
        .await,
        "worker 1 must register its heartbeat"
    );

    // Wait deterministically for worker1 recovery loop to recover and execute the abandoned job
    tokio::time::timeout(Duration::from_secs(3), notify.notified())
        .await
        .expect("worker1 should recover and execute the abandoned job");

    assert_eq!(
        executed_counter.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(queue.pending_count().await.unwrap(), 0);
    assert_eq!(queue.dead_letter_count().await.unwrap(), 0);

    let _ = worker1_handle
        .try_shutdown(Duration::from_millis(200))
        .await;
}
