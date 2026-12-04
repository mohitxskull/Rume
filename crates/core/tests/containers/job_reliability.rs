#![cfg(all(feature = "postgres", feature = "redis"))]

use std::sync::Arc;
use std::time::Duration;

use rume::jobs::{
    HeartbeatRegistry, IdempotencyStatus, IdempotencyStore, JobQueue, PostgresJobQueue,
    RedisHeartbeatRegistry, RedisIdempotencyStore,
};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::redis::Redis;
use tokio::time::sleep;

use crate::common;

async fn start_redis_pool() -> (
    &'static testcontainers_modules::testcontainers::ContainerAsync<Redis>,
    rume::redis::RedisPool,
) {
    let node = common::containers::shared_redis().await;
    let pool = common::containers::create_isolated_redis_pool().await;
    (node, rume::redis::RedisPool::new(pool))
}

async fn start_postgres_queue() -> (
    &'static testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
    Arc<PostgresJobQueue>,
) {
    let node = common::containers::shared_postgres().await;
    let (_db_name, config) = common::containers::create_isolated_postgres_db().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("pg pool");
    let queue = Arc::new(
        PostgresJobQueue::connect_and_migrate(pool)
            .await
            .expect("schema"),
    );
    (node, queue)
}

#[tokio::test]
async fn idempotency_store_lifecycle() {
    let (_node, pool) = start_redis_pool().await;
    let store = RedisIdempotencyStore::new(pool);

    // 1. Initial attempt: New
    let status = store
        .try_acquire("req_order_123", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(status, IdempotencyStatus::New);

    // 2. Second attempt while in progress: InProgress
    let status2 = store
        .try_acquire("req_order_123", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(status2, IdempotencyStatus::InProgress);

    // 3. Complete execution
    store
        .complete("req_order_123", Some(b"order_created".to_vec()))
        .await
        .unwrap();

    // 4. Third attempt after completion: Completed with saved result
    let status3 = store
        .try_acquire("req_order_123", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(
        status3,
        IdempotencyStatus::Completed(Some(b"order_created".to_vec()))
    );

    // 5. Another key can be released
    let status_other = store
        .try_acquire("req_fail_456", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(status_other, IdempotencyStatus::New);

    store.release("req_fail_456").await.unwrap();

    let status_retry = store
        .try_acquire("req_fail_456", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(status_retry, IdempotencyStatus::New);
}

#[tokio::test]
async fn idempotency_store_extend_lock_token_validation() {
    let (_node, pool) = start_redis_pool().await;
    let store = RedisIdempotencyStore::new(pool);

    let key = format!("req_ext_{}", uuid::Uuid::new_v4());
    let token_a = "token-owner-a";
    let token_b = "token-imposter-b";

    // 1. Acquire with token A
    let status = store
        .try_acquire_with_token(&key, token_a, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(status, IdempotencyStatus::New);

    // 2. Imposter cannot extend lock
    let err_b = store
        .extend_lock_with_token(&key, token_b, Duration::from_secs(10))
        .await;
    assert!(
        err_b.is_err(),
        "extending lock with mismatched token must fail"
    );

    // 3. Genuine owner can extend lock
    store
        .extend_lock_with_token(&key, token_a, Duration::from_secs(10))
        .await
        .expect("genuine owner must be able to extend lock");

    // 4. Complete with token A
    store
        .complete_with_token(&key, token_a, Some(b"done".to_vec()))
        .await
        .expect("complete with token A");

    // 5. Extending completed lock must fail
    let err_completed = store
        .extend_lock_with_token(&key, token_a, Duration::from_secs(10))
        .await;
    assert!(
        err_completed.is_err(),
        "extending completed idempotency key must fail"
    );
}

#[tokio::test]
async fn worker_heartbeat_tracking_and_reaping() {
    let (_node, pool) = start_redis_pool().await;
    let tracker = RedisHeartbeatRegistry::new(pool).with_namespace(
        rume::redis::RedisNamespace::new(format!("test:heartbeats:{}", uuid::Uuid::new_v4()))
            .expect("valid heartbeat namespace"),
    );

    // Worker 1 alive with 100ms TTL
    tracker
        .record_heartbeat("worker_1", Duration::from_millis(100))
        .await
        .unwrap();

    // Worker 2 alive with 2000ms TTL
    tracker
        .record_heartbeat("worker_2", Duration::from_secs(2))
        .await
        .unwrap();

    assert!(tracker.is_alive("worker_1").await.unwrap());
    assert!(tracker.is_alive("worker_2").await.unwrap());

    // Sleep past Worker 1 TTL
    sleep(Duration::from_millis(150)).await;

    assert!(!tracker.is_alive("worker_1").await.unwrap());
    assert!(tracker.is_alive("worker_2").await.unwrap());

    // Reap dead workers
    let dead = tracker.reap_dead_workers().await.unwrap();
    assert_eq!(dead, vec!["worker_1"]);

    // Worker 2 is still active
    assert!(tracker.is_alive("worker_2").await.unwrap());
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
    let (_pg_node, queue) = start_postgres_queue().await;
    let (_redis_node, redis_pool) = start_redis_pool().await;
    let idempotency_store = Arc::new(RedisIdempotencyStore::new(redis_pool));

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
    let (_pg_node, queue) = start_postgres_queue().await;
    let (_redis_node, redis_pool) = start_redis_pool().await;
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

    // Wait for crashed-worker-99 heartbeat to expire
    sleep(Duration::from_millis(60)).await;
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
    let mut alive = false;
    for _ in 0..20 {
        if heartbeats.is_alive("worker-active-1").await.unwrap() {
            alive = true;
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(alive);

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
