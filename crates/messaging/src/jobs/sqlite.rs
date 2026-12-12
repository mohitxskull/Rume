//! SQLite-backed durable background job queue.
//!
//! [`SqliteJobQueue`] is an alias over the shared [`SqlJobQueue`]
//! implementation.

use rume_data::sql::SqlitePool;

use rume_data::persistence::SqliteBackend;

use super::sql::SqlJobQueue;

/// SQLite-backed implementation of [`JobQueue`](super::queue::JobQueue).
pub type SqliteJobQueue = SqlJobQueue<SqliteBackend>;

impl SqlJobQueue<SqliteBackend> {
    /// Schema DDL for durable background jobs in SQLite.
    pub const SCHEMA: &'static str = crate::sql::SQLITE_JOBS_SCHEMA;

    /// Creates a new SQLite job queue with a 60-second default lease duration.
    pub fn new(pool: SqlitePool) -> Self {
        Self::from_database_backend(SqliteBackend::from_pool(pool))
    }

    /// Creates a job queue from a [`SqliteBackend`].
    pub fn from_backend(backend: &SqliteBackend) -> Self {
        Self::from_database_backend(backend.clone())
    }

    /// Runs the jobs migrations and creates a queue over `pool`.
    pub async fn connect_and_migrate(pool: SqlitePool) -> Result<Self, super::error::JobError> {
        Self::from_migrated(SqliteBackend::from_pool(pool)).await
    }

    /// Runs the jobs migrations and creates a queue over an existing SQLite backend.
    pub async fn migrate_and_connect(
        backend: &SqliteBackend,
    ) -> Result<Self, super::error::JobError> {
        Self::from_migrated(backend.clone()).await
    }

    /// Returns a reference to the underlying SQLite connection pool.
    #[cfg(feature = "test-utils")]
    pub fn pool(&self) -> &SqlitePool {
        rume_data::persistence::RawPoolAccess::raw_pool(self.backend())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rume_data::persistence::DatabaseBackend;
    use rume_data::sql::SqlitePool;
    use serde::{Deserialize, Serialize};

    use crate::jobs::error::JobError;
    use crate::jobs::job::{BoxFuture, Job};
    use crate::jobs::queue::JobQueue;
    use crate::jobs::retry::RetryPolicy;

    use super::*;

    /// Bounded, yielding wait: polls `cond` without blind wall-clock sleeps.
    async fn wait_for(mut cond: impl FnMut() -> bool, what: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::task::yield_now().await;
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    struct SampleJob {
        msg: String,
    }

    impl Job for SampleJob {
        const NAME: &'static str = "sample_job";
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    struct PriorityJob {
        label: String,
        prio: i32,
        target_queue: String,
    }

    impl Job for PriorityJob {
        const NAME: &'static str = "priority_job";

        fn queue(&self) -> &str {
            &self.target_queue
        }

        fn priority(&self) -> i32 {
            self.prio
        }
    }

    async fn setup_sqlite_queue() -> SqliteJobQueue {
        let pool = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        SqliteJobQueue::migrate_and_connect(&SqliteBackend::from_pool(pool))
            .await
            .expect("init_schema")
    }

    #[tokio::test]
    async fn sqlite_job_queue_enqueues_dequeues_acks_and_dead_letters() {
        let queue = setup_sqlite_queue().await;

        let id1 = queue
            .enqueue(SampleJob {
                msg: "first".into(),
            })
            .await
            .expect("enqueue first");
        let id2 = queue
            .enqueue(SampleJob {
                msg: "second".into(),
            })
            .await
            .expect("enqueue second");
        assert_eq!(queue.pending_count().await.expect("pending_count"), 2);

        let claimed1 = queue
            .dequeue_for("worker-a")
            .await
            .expect("dequeue 1")
            .expect("job 1 present");
        assert_eq!(claimed1.id, id1);
        assert_eq!(claimed1.attempt, 1);
        let token1 = claimed1.lease_token.clone().expect("lease_token 1");

        queue.ack(&claimed1.id, &token1).await.expect("ack job 1");
        assert_eq!(queue.pending_count().await.expect("pending_count"), 1);

        let claimed2 = queue
            .dequeue_for("worker-a")
            .await
            .expect("dequeue 2")
            .expect("job 2 present");
        assert_eq!(claimed2.id, id2);
        let token2 = claimed2.lease_token.clone().expect("lease_token 2");

        queue
            .dead_letter(claimed2, &token2, "fatal error".into())
            .await
            .expect("dead_letter job 2");
        assert_eq!(queue.pending_count().await.expect("pending_count"), 0);
        assert_eq!(
            queue.dead_letter_count().await.expect("dead_letter_count"),
            1
        );

        let dlq = queue
            .list_dead_letters(10)
            .await
            .expect("list_dead_letters");
        assert_eq!(dlq.len(), 1);
        assert_eq!(dlq[0].id, id2);

        queue
            .replay_dead_letter(&id2)
            .await
            .expect("replay_dead_letter");
        assert_eq!(
            queue.dead_letter_count().await.expect("dlq after replay"),
            0
        );
        assert_eq!(
            queue.pending_count().await.expect("pending after replay"),
            1
        );
    }

    #[tokio::test]
    async fn job_queue_orders_by_priority_desc_then_available_at() {
        let queue = setup_sqlite_queue().await;

        let low_id = queue
            .enqueue(PriorityJob {
                label: "low".into(),
                prio: 1,
                target_queue: "default".into(),
            })
            .await
            .expect("enqueue low");
        let high_id = queue
            .enqueue(PriorityJob {
                label: "high".into(),
                prio: 100,
                target_queue: "default".into(),
            })
            .await
            .expect("enqueue high");
        let med_id = queue
            .enqueue(PriorityJob {
                label: "med".into(),
                prio: 50,
                target_queue: "default".into(),
            })
            .await
            .expect("enqueue med");

        let j1 = queue.dequeue_for("w1").await.unwrap().unwrap();
        let j2 = queue.dequeue_for("w1").await.unwrap().unwrap();
        let j3 = queue.dequeue_for("w1").await.unwrap().unwrap();

        assert_eq!(j1.id, high_id);
        assert_eq!(j1.priority, 100);
        assert_eq!(j2.id, med_id);
        assert_eq!(j2.priority, 50);
        assert_eq!(j3.id, low_id);
        assert_eq!(j3.priority, 1);
    }

    #[tokio::test]
    async fn job_queue_filters_by_named_queue() {
        let queue = setup_sqlite_queue().await;

        let email_id = queue
            .enqueue(PriorityJob {
                label: "email".into(),
                prio: 0,
                target_queue: "emails".into(),
            })
            .await
            .expect("enqueue email");
        let billing_id = queue
            .enqueue(PriorityJob {
                label: "billing".into(),
                prio: 10,
                target_queue: "billing".into(),
            })
            .await
            .expect("enqueue billing");

        let claimed_email = queue
            .dequeue_from("w1", Some(&["emails"]))
            .await
            .expect("dequeue emails")
            .expect("email job present");
        assert_eq!(claimed_email.id, email_id);
        assert_eq!(claimed_email.queue, "emails");

        // No more jobs in "emails", even though "billing" has a higher-priority job.
        assert!(
            queue
                .dequeue_from("w1", Some(&["emails"]))
                .await
                .expect("dequeue empty emails")
                .is_none()
        );

        let claimed_billing = queue
            .dequeue_from("w1", Some(&["billing"]))
            .await
            .expect("dequeue billing")
            .expect("billing job present");
        assert_eq!(claimed_billing.id, billing_id);
        assert_eq!(claimed_billing.queue, "billing");
    }

    #[tokio::test]
    async fn sqlite_job_queue_defer_idempotency_and_reclaim() {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        struct IdempJob {
            key: String,
        }

        impl Job for IdempJob {
            const NAME: &'static str = "idemp_job";

            fn idempotency_key(&self) -> Option<String> {
                Some(self.key.clone())
            }
        }

        let queue = setup_sqlite_queue().await;

        let id1 = queue
            .enqueue(IdempJob {
                key: "dedup-1".into(),
            })
            .await
            .expect("enqueue 1");
        let id2 = queue
            .enqueue(IdempJob {
                key: "dedup-1".into(),
            })
            .await
            .expect("enqueue duplicate");
        assert_eq!(id1, id2);
        assert_eq!(queue.pending_count().await.unwrap(), 1);

        let claimed = queue.dequeue_for("worker-1").await.unwrap().unwrap();
        assert_eq!(claimed.attempt, 1);
        let tok = claimed.lease_token.clone().unwrap();

        queue
            .renew_lease(&claimed.id, &tok, Duration::from_secs(30))
            .await
            .expect("renew_lease");

        // Defer must decrement attempt back to 0 so next dequeue sees attempt == 1.
        queue
            .defer(claimed, &tok, Duration::ZERO)
            .await
            .expect("defer");
        let reclaimed = queue.dequeue_for("worker-2").await.unwrap().unwrap();
        assert_eq!(reclaimed.attempt, 1);

        // A live lease protects the job even when the worker is presumed dead.
        let reaped = queue
            .reclaim_abandoned_jobs(&["worker-2".to_string()])
            .await
            .expect("reclaim_abandoned_jobs");
        assert_eq!(reaped, 0);

        use rume_data::persistence::{DatabaseBackend, DbValue};
        queue
            .backend()
            .execute_params(
                "UPDATE rume_jobs SET lease_expires_at = ? WHERE id = ?",
                &[DbValue::from(0_i64), DbValue::from(reclaimed.id.as_str())],
            )
            .await
            .expect("expire lease");

        let reaped = queue
            .reclaim_abandoned_jobs(&["worker-2".to_string()])
            .await
            .expect("reclaim_abandoned_jobs");
        assert_eq!(reaped, 1);
        assert_eq!(queue.pending_count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn reap_dead_worker_does_not_steal_job_with_active_lease() {
        use rume_data::persistence::{DatabaseBackend, DbValue};

        let queue = setup_sqlite_queue().await;
        let id = queue
            .enqueue(SampleJob {
                msg: "leased".into(),
            })
            .await
            .expect("enqueue");
        let claimed = queue
            .dequeue_for("worker-1")
            .await
            .expect("dequeue")
            .expect("claimed");
        assert_eq!(claimed.id, id);

        // The worker is presumed dead, but its job lease is still live: do not
        // steal the job from a healthy worker on a heartbeat blip.
        let reaped = queue
            .reclaim_abandoned_jobs(&["worker-1".to_string()])
            .await
            .expect("reap active lease");
        assert_eq!(reaped, 0);

        queue
            .backend()
            .execute_params(
                "UPDATE rume_jobs SET lease_expires_at = ? WHERE id = ?",
                &[DbValue::from(0_i64), DbValue::from(id.as_str())],
            )
            .await
            .expect("expire lease");
        let reaped = queue
            .reclaim_abandoned_jobs(&["worker-1".to_string()])
            .await
            .expect("reap expired lease");
        assert_eq!(reaped, 1);
    }

    #[tokio::test]
    async fn sqlite_renew_lease_rejects_already_expired_lease() {
        #[derive(Debug, Serialize, Deserialize)]
        struct ShortLeaseJob;

        impl Job for ShortLeaseJob {
            const NAME: &'static str = "test.short_lease";
        }

        let pool = rume_data::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let queue = SqliteJobQueue::migrate_and_connect(&SqliteBackend::from_pool(pool))
            .await
            .unwrap();

        queue.enqueue(ShortLeaseJob).await.unwrap();
        let claimed = queue.dequeue_for("worker-1").await.unwrap().unwrap();
        let tok = claimed.lease_token.clone().unwrap();

        // Why backdate: the lease check uses the database clock, so expiring the
        // stored row is exact and needs no wall-clock sleep.
        queue
            .backend()
            .execute_params(
                "UPDATE rume_jobs SET lease_expires_at = 0 WHERE id = ?",
                &[rume_data::persistence::DbValue::Text(claimed.id.clone())],
            )
            .await
            .expect("expire lease");

        let err = queue
            .renew_lease(&claimed.id, &tok, Duration::from_secs(30))
            .await
            .expect_err("renewing an already-expired lease must fail");
        assert!(
            matches!(err, JobError::Fatal(_)),
            "expected Fatal error on expired lease renewal, got {err:?}"
        );
    }

    #[tokio::test]
    async fn sqlite_poison_pill_job_dead_letters_without_reexecuting_handler() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::jobs::{JobContext, JobHandler, JobRegistry, JobWorker};

        #[derive(Debug, Serialize, Deserialize)]
        struct PoisonJob {
            id: String,
        }

        impl Job for PoisonJob {
            const NAME: &'static str = "test.poison_pill";

            fn retry_policy(&self) -> RetryPolicy {
                RetryPolicy::new().with_max_attempts(1)
            }
        }

        struct CountingHandler(Arc<AtomicUsize>);

        impl JobHandler<PoisonJob> for CountingHandler {
            fn handle<'a>(
                &'a self,
                _ctx: &'a JobContext,
                _job: PoisonJob,
            ) -> BoxFuture<'a, Result<(), JobError>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        }

        let backend = rume_data::persistence::SqliteBackend::in_memory()
            .await
            .expect("sqlite");
        let queue = Arc::new(
            SqliteJobQueue::migrate_and_connect(&backend)
                .await
                .expect("init_schema"),
        );

        queue
            .enqueue(PoisonJob { id: "p-1".into() })
            .await
            .expect("enqueue");

        // Simulate worker 1 claiming the job (attempt = 1 == max_attempts) and crashing without ack.
        let claimed = queue
            .dequeue_for("crashed-worker")
            .await
            .expect("dequeue")
            .expect("job claimed");
        assert_eq!(claimed.attempt, 1);

        // Expire the stored lease exactly instead of sleeping past it.
        queue
            .backend()
            .execute_params(
                "UPDATE rume_jobs SET lease_expires_at = 0 WHERE id = ?",
                &[rume_data::persistence::DbValue::Text(claimed.id.clone())],
            )
            .await
            .expect("expire lease");

        let executions = Arc::new(AtomicUsize::new(0));
        let mut registry = JobRegistry::new();
        registry.register(CountingHandler(Arc::clone(&executions)));

        let worker = JobWorker::with_concurrency_limit(Arc::clone(&queue), Arc::new(registry), 2);
        let handle = worker.start();

        // Wait until the worker claims the expired row and dead-letters it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while queue.dead_letter_count().await.expect("dlq count") != 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for dead letter"
            );
            tokio::task::yield_now().await;
        }

        assert!(
            handle.shutdown(Duration::from_secs(2)).await,
            "worker shutdown must drain cleanly"
        );

        assert_eq!(
            queue.dead_letter_count().await.expect("dlq count"),
            1,
            "expired max_attempts=1 job must be dead-lettered"
        );
        assert_eq!(queue.pending_count().await.expect("pending count"), 0);
        assert_eq!(
            executions.load(Ordering::SeqCst),
            0,
            "handler must NOT be re-executed after attempt exceeded max_attempts"
        );
    }

    #[tokio::test]
    async fn sqlite_worker_fast_queue_not_blocked_by_saturated_slow_queue() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        use crate::jobs::{JobContext, JobHandler, JobRegistry, JobWorker};

        #[derive(Debug, Serialize, Deserialize)]
        struct SlowJob;

        impl Job for SlowJob {
            const NAME: &'static str = "test.slow_queue_job";
            fn queue(&self) -> &str {
                "slow"
            }
        }

        #[derive(Debug, Serialize, Deserialize)]
        struct FastJob;

        impl Job for FastJob {
            const NAME: &'static str = "test.fast_queue_job";
            fn queue(&self) -> &str {
                "fast"
            }
        }

        struct SlowHandler {
            started: Arc<AtomicUsize>,
            completed: Arc<AtomicUsize>,
            release: Arc<Notify>,
        }

        impl JobHandler<SlowJob> for SlowHandler {
            fn handle<'a>(
                &'a self,
                _ctx: &'a JobContext,
                _job: SlowJob,
            ) -> BoxFuture<'a, Result<(), JobError>> {
                let started = Arc::clone(&self.started);
                let completed = Arc::clone(&self.completed);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    release.notified().await;
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        struct FastHandler(Arc<AtomicUsize>);

        impl JobHandler<FastJob> for FastHandler {
            fn handle<'a>(
                &'a self,
                _ctx: &'a JobContext,
                _job: FastJob,
            ) -> BoxFuture<'a, Result<(), JobError>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        }

        let backend = rume_data::persistence::SqliteBackend::in_memory()
            .await
            .expect("sqlite");
        let queue = Arc::new(
            SqliteJobQueue::migrate_and_connect(&backend)
                .await
                .expect("init_schema"),
        );

        // Enqueue 2 slow jobs (slow queue concurrency = 1) and 2 fast jobs.
        queue.enqueue(SlowJob).await.expect("slow 1");
        queue.enqueue(SlowJob).await.expect("slow 2");
        queue.enqueue(FastJob).await.expect("fast 1");
        queue.enqueue(FastJob).await.expect("fast 2");

        let slow_started = Arc::new(AtomicUsize::new(0));
        let slow_completed = Arc::new(AtomicUsize::new(0));
        let slow_release = Arc::new(Notify::new());
        let fast_completed = Arc::new(AtomicUsize::new(0));

        let mut registry = JobRegistry::new();
        registry.register(SlowHandler {
            started: Arc::clone(&slow_started),
            completed: Arc::clone(&slow_completed),
            release: Arc::clone(&slow_release),
        });
        registry.register(FastHandler(Arc::clone(&fast_completed)));

        let worker = JobWorker::with_concurrency_limit(Arc::clone(&queue), Arc::new(registry), 4)
            .with_queues(["slow", "fast"])
            .with_queue_concurrency("slow", 1);
        let handle = worker.start();

        // Both fast jobs must complete while the slow queue is saturated with slow_1 still running.
        wait_for(
            || {
                fast_completed.load(Ordering::SeqCst) == 2
                    && slow_started.load(Ordering::SeqCst) == 1
            },
            "expected state",
        )
        .await;

        assert_eq!(
            fast_completed.load(Ordering::SeqCst),
            2,
            "fast queue jobs must complete while slow queue is saturated"
        );
        assert_eq!(
            slow_started.load(Ordering::SeqCst),
            1,
            "slow queue concurrency=1 must allow only 1 slow job in flight"
        );
        assert_eq!(slow_completed.load(Ordering::SeqCst), 0);

        // Release both slow jobs one by one.
        slow_release.notify_one();
        wait_for(
            || slow_started.load(Ordering::SeqCst) == 2,
            "expected state",
        )
        .await;
        slow_release.notify_one();

        wait_for(
            || slow_completed.load(Ordering::SeqCst) == 2,
            "expected state",
        )
        .await;
        assert_eq!(slow_completed.load(Ordering::SeqCst), 2);

        assert!(
            handle.shutdown(Duration::from_secs(2)).await,
            "worker shutdown must drain cleanly"
        );
    }

    #[tokio::test]
    async fn sqlite_worker_unrestricted_queues_excludes_saturated_high_priority_queue() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        use crate::jobs::job::{JobContext, JobHandler};
        use crate::jobs::worker::{JobRegistry, JobWorker};

        #[derive(Debug, Serialize, Deserialize)]
        struct HighPrioSlowJob {
            id: u32,
        }
        impl Job for HighPrioSlowJob {
            const NAME: &'static str = "rc30_high_prio_slow";
            fn queue(&self) -> &str {
                "slow_hp"
            }
            fn priority(&self) -> i32 {
                100
            }
        }

        #[derive(Debug, Serialize, Deserialize)]
        struct LowPrioFastJob {
            id: u32,
        }
        impl Job for LowPrioFastJob {
            const NAME: &'static str = "rc30_low_prio_fast";
            fn queue(&self) -> &str {
                "fast_lp"
            }
            fn priority(&self) -> i32 {
                0
            }
        }

        struct BlockingSlowHandler {
            started: Arc<AtomicUsize>,
            completed: Arc<AtomicUsize>,
            release: Arc<Notify>,
        }
        impl JobHandler<HighPrioSlowJob> for BlockingSlowHandler {
            fn handle<'a>(
                &'a self,
                _ctx: &'a JobContext,
                _job: HighPrioSlowJob,
            ) -> BoxFuture<'a, Result<(), JobError>> {
                let started = Arc::clone(&self.started);
                let completed = Arc::clone(&self.completed);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    release.notified().await;
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        struct FastHandler {
            completed: Arc<AtomicUsize>,
        }
        impl JobHandler<LowPrioFastJob> for FastHandler {
            fn handle<'a>(
                &'a self,
                _ctx: &'a JobContext,
                _job: LowPrioFastJob,
            ) -> BoxFuture<'a, Result<(), JobError>> {
                let completed = Arc::clone(&self.completed);
                Box::pin(async move {
                    completed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
        }

        let pool = rume_data::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("sqlite memory");
        let queue = Arc::new(
            SqliteJobQueue::connect_and_migrate(pool)
                .await
                .expect("init schema"),
        );

        // Enqueue 2 high-priority slow jobs and 1 low-priority fast job.
        queue.enqueue(HighPrioSlowJob { id: 1 }).await.unwrap();
        queue.enqueue(HighPrioSlowJob { id: 2 }).await.unwrap();
        queue.enqueue(LowPrioFastJob { id: 1 }).await.unwrap();

        let slow_started = Arc::new(AtomicUsize::new(0));
        let slow_completed = Arc::new(AtomicUsize::new(0));
        let slow_release = Arc::new(Notify::new());
        let fast_completed = Arc::new(AtomicUsize::new(0));

        let mut registry = JobRegistry::new();
        registry.register(BlockingSlowHandler {
            started: Arc::clone(&slow_started),
            completed: Arc::clone(&slow_completed),
            release: Arc::clone(&slow_release),
        });
        registry.register(FastHandler {
            completed: Arc::clone(&fast_completed),
        });

        // Notice: `queues == None` (no `.with_queues(...)`), only `.with_queue_concurrency("slow_hp", 1)`.
        let worker = JobWorker::new(Arc::clone(&queue), Arc::new(registry))
            .with_concurrency(4)
            .with_queue_concurrency("slow_hp", 1);

        let handle = worker.start();

        wait_for(
            || {
                fast_completed.load(Ordering::SeqCst) == 1
                    && slow_started.load(Ordering::SeqCst) == 1
            },
            "expected state",
        )
        .await;

        assert_eq!(
            fast_completed.load(Ordering::SeqCst),
            1,
            "low-priority fast queue must complete immediately without starvation when high-priority slow queue is saturated (queues == None)"
        );
        assert_eq!(slow_started.load(Ordering::SeqCst), 1);
        assert_eq!(slow_completed.load(Ordering::SeqCst), 0);

        // Release both slow jobs and shut down cleanly.
        slow_release.notify_one();
        wait_for(
            || slow_started.load(Ordering::SeqCst) == 2,
            "expected state",
        )
        .await;
        slow_release.notify_one();
        wait_for(
            || slow_completed.load(Ordering::SeqCst) == 2,
            "expected state",
        )
        .await;
        assert_eq!(slow_completed.load(Ordering::SeqCst), 2);
        assert!(handle.shutdown(Duration::from_secs(2)).await);
    }
}
