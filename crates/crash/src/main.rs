//! Subprocess crash and recovery harness for production failure qualification.
//!
//! Spawns dedicated child processes that perform transactional persistence, durable outbox
//! claims, or worker job leases, and then either hang (for external SIGKILL) or abruptly exit
//! (`exit(137)`) without executing drop handlers, in-memory cleanup, or graceful drain.

#![forbid(unsafe_code)]

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use rume::jobs::{JobContext, JobQueue, PostgresJobQueue};
use rume::outbox::{
    OutboxMessage, OutboxRelay, OutboxRelayConfig, OutboxRepository, TransactionalOutbox,
};
use rume::persistence::DbValue;
use rume::persistence::config::DatabaseConfig;
use rume::persistence::pool::DatabasePool;
use rume::persistence::postgres::PostgresBackend;
use rume::persistence::{DatabaseBackend, DatabaseTransaction};
use rume::workflow::saga::{Saga, SagaError, SagaStore, SqlSagaStore};
use rume::workflow::{
    Advance, AdvanceJob, Engine, Error as WorkflowError, QueueScheduler, Run, RunId,
    SqlWorkflowStore, Store, Workflow, WorkflowRecovery, WorkflowRegistry, WorkflowWorker,
};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPoolOptions;

// Crash test SQL, externalized from inline string literals.
const CRASH_SIDE_EFFECTS_TABLE: &str = include_str!("../sql/crash_side_effects_table.sql");
const CRASH_SIDE_EFFECTS_INSERT: &str = include_str!("../sql/crash_side_effects_insert.sql");
const CRASH_ORDERS_TABLE: &str = include_str!("../sql/crash_orders_table.sql");

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("Usage: rume-crash <worker|outbox|leader|workflow|saga> <action> [options...]");
        std::process::exit(1);
    }

    let mode = &args[1];
    let action = &args[2];

    match mode.as_str() {
        "worker" => handle_worker(action, &args[3..]).await?,
        "outbox" => handle_outbox(action, &args[3..]).await?,
        "leader" => handle_leader(action, &args[3..]).await?,
        "workflow" => handle_workflow(action, &args[3..]).await?,
        "saga" => handle_saga(action, &args[3..]).await?,
        "sqlite" => handle_sqlite(action, &args[3..]).await?,
        "mysql" => handle_mysql(action, &args[3..]).await?,
        "http" => handle_http(action).await?,
        "batch" => handle_batch(action, &args[3..]).await?,
        other => {
            eprintln!("Unknown mode: {other}");
            std::process::exit(1);
        }
    }

    Ok(())
}

async fn handle_worker(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_url = get_arg(args, "--db-url").expect("--db-url required");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await?;
    let lease_ms: u64 = get_arg(args, "--lease-ms")
        .unwrap_or_else(|| "1000".into())
        .parse()?;
    let queue = PostgresJobQueue::migrate_and_connect(&PostgresBackend::from_pool(pool.clone()))
        .await?
        .with_lease_duration(Duration::from_millis(lease_ms));

    match action {
        "claim-and-hold" => {
            let worker_id =
                get_arg(args, "--worker-id").unwrap_or_else(|| "worker-process-a".into());
            let job = queue.dequeue_for(&worker_id).await?;
            if let Some(j) = job {
                println!("CLAIM_ACQUIRED:{}", j.id);
                std::io::stdout().flush()?;
                // Hold lease until killed by parent process (SIGKILL)
                tokio::time::sleep(Duration::from_secs(300)).await;
            } else {
                eprintln!("No pending job found to claim");
                std::process::exit(2);
            }
        }
        "execute-and-crash-before-ack" => {
            let worker_id =
                get_arg(args, "--worker-id").unwrap_or_else(|| "worker-process-a".into());
            let job = queue.dequeue().await?;
            if let Some(j) = job {
                // Perform side-effect: insert into test audit marker table
                sqlx::query(CRASH_SIDE_EFFECTS_TABLE).execute(&pool).await?;
                sqlx::query(CRASH_SIDE_EFFECTS_INSERT)
                    .bind(&j.id)
                    .bind(&worker_id)
                    .execute(&pool)
                    .await?;

                println!("SIDE_EFFECT_EXECUTED:{}", j.id);
                std::io::stdout().flush()?;
                // Abrupt crash without running ack or drop cleanup
                std::process::exit(137);
            } else {
                eprintln!("No pending job to execute");
                std::process::exit(2);
            }
        }
        "zombie-ack-stale-token" => {
            let worker_id =
                get_arg(args, "--worker-id").unwrap_or_else(|| "zombie-worker-a".into());
            let marker_path =
                get_arg(args, "--marker-path").expect("--marker-path required for zombie ack");
            let job = queue.dequeue_for(&worker_id).await?;
            let Some(job) = job else {
                eprintln!("No pending job for the zombie worker to claim");
                std::process::exit(2);
            };
            let token = job
                .lease_token
                .clone()
                .expect("claimed job must have lease token");
            println!("ZOMBIE_CLAIMED:{}:{}", job.id, token.as_str());
            std::io::stdout().flush()?;

            // The parent reclaims the expired job and only then drops the marker,
            // so the stale ack/renew below is deterministic (no sleeps).
            wait_for_marker(&marker_path).await;

            let renew = queue
                .renew_lease(&job.id, &token, Duration::from_millis(lease_ms))
                .await;
            let ack = queue.ack(&job.id, &token).await;
            println!(
                "ZOMBIE_RENEW:{}",
                if renew.is_err() {
                    "rejected"
                } else {
                    "accepted"
                }
            );
            println!(
                "ZOMBIE_ACK:{}",
                if ack.is_err() { "rejected" } else { "accepted" }
            );
            std::io::stdout().flush()?;
        }
        "recover-worker" => {
            let worker_id =
                get_arg(args, "--worker-id").unwrap_or_else(|| "worker-process-b".into());
            // Attempt to claim the expired job
            let job = queue.dequeue_for(&worker_id).await?;
            if let Some(j) = job {
                let lease_token = j
                    .lease_token
                    .clone()
                    .expect("claimed job must have lease token");
                queue.ack(&j.id, &lease_token).await?;
                println!("JOB_ACKED:{}", j.id);
                std::io::stdout().flush()?;
            } else {
                eprintln!("Recovery worker found no expired/pending jobs");
                std::process::exit(3);
            }
        }
        other => {
            eprintln!("Unknown worker action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_batch(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_url = get_arg(args, "--db-url").expect("--db-url required");
    let batch_id = get_arg(args, "--batch-id").expect("--batch-id required");
    let config = DatabaseConfig::new(&db_url).with_max_connections(5);
    let backend = PostgresBackend::connect(&config).await?;
    let queue = PostgresJobQueue::migrate_and_connect(&backend).await?;
    let store = rume::jobs::SqlBatchStore::from_migrated(backend).await?;
    use rume::jobs::BatchStore as _;

    match action {
        // Records one job's success (the last one finishes the batch and
        // enqueues its callbacks in the same transaction), then holds until
        // the parent SIGKILLs this process.
        "record-and-hold" => {
            let job = queue
                .dequeue_for("batch-crash-worker")
                .await?
                .expect("a batch job must be queued");
            store
                .record_job_success(&rume::jobs::BatchId(batch_id), &job.id)
                .await?;
            println!("BATCH_RECORDED:{}", job.id);
            std::io::stdout().flush()?;
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
        other => {
            eprintln!("Unknown batch action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_http(action: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match action {
        // Serves a real Rume HTTP app on an ephemeral port and shuts down on
        // SIGTERM, so the parent can race a slow in-flight request against the
        // graceful drain.
        "serve-and-wait-sigterm" => {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let app = rume::Rume::new()
                // The pre-drain window keeps the listener open after SIGTERM,
                // so the parent can observe readiness flip to 503.
                .shutdown_pre_drain_delay(Duration::from_secs(2))
                .router(rume::routing::app_health_routes())
                .get("/slow", || async {
                    println!("SLOW_HANDLER_STARTED");
                    let _ = std::io::stdout().flush();
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    "slow-done"
                })
                .get("/fast", || async { "fast-done" });
            println!("HTTP_LISTENING:{addr}");
            std::io::stdout().flush()?;
            app.run_with_listener_and_signal(listener, async {
                #[cfg(unix)]
                {
                    let mut terminate =
                        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                            .expect("install SIGTERM handler");
                    terminate.recv().await;
                }
                #[cfg(not(unix))]
                {
                    tokio::signal::ctrl_c()
                        .await
                        .expect("install Ctrl-C handler");
                }
            })
            .await?;
            println!("HTTP_SHUTDOWN_CLEAN");
            std::io::stdout().flush()?;
        }
        other => {
            eprintln!("Unknown http action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_mysql(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_url = get_arg(args, "--db-url").expect("--db-url required");
    let config = DatabaseConfig::new(&db_url).with_max_connections(5);
    let backend = rume::persistence::MysqlBackend::new(&config)?;
    let queue = rume::jobs::MysqlJobQueue::from_migrated(backend).await?;

    match action {
        "claim-and-hold" => {
            let worker_id = get_arg(args, "--worker-id").unwrap_or_else(|| "mysql-worker-a".into());
            let job = queue.dequeue_for(&worker_id).await?;
            if let Some(job) = job {
                println!("MYSQL_CLAIM_ACQUIRED:{}", job.id);
                std::io::stdout().flush()?;
                // Hold the lease until the parent SIGKILLs this process.
                tokio::time::sleep(Duration::from_secs(300)).await;
            } else {
                eprintln!("No pending MySQL job found to claim");
                std::process::exit(2);
            }
        }
        "recover-worker" => {
            let worker_id = get_arg(args, "--worker-id").unwrap_or_else(|| "mysql-worker-b".into());
            let job = queue.dequeue_for(&worker_id).await?;
            if let Some(job) = job {
                let token = job
                    .lease_token
                    .clone()
                    .expect("claimed job must have lease token");
                queue.ack(&job.id, &token).await?;
                println!("MYSQL_JOB_ACKED:{}", job.id);
                std::io::stdout().flush()?;
            } else {
                eprintln!("Recovery worker found no expired/pending MySQL jobs");
                std::process::exit(3);
            }
        }
        other => {
            eprintln!("Unknown mysql action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_sqlite(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_path = get_arg(args, "--db-path").expect("--db-path required");
    let backend = rume::persistence::SqliteBackend::open(&db_path).await?;
    backend.init_outbox_table().await?;
    // Schema outside the transaction: after a crash rollback the table must
    // still exist (empty) so the parent can prove the row never committed.
    backend
        .execute("CREATE TABLE IF NOT EXISTS crash_wal (id TEXT PRIMARY KEY)")
        .await?;

    match action {
        // Opens a WAL write transaction, enlists an outbox row and a business
        // row, then holds it open until the parent SIGKILLs this process.
        "wal-hold" => {
            let tx = backend.begin_immediate_transaction().await?;
            tx.execute("INSERT INTO crash_wal (id) VALUES ('uncommitted')")
                .await?;
            let message = OutboxMessage::new("wal-crash", "OrderCreated", b"{}".to_vec());
            backend
                .save_tx(&tx, message)
                .await
                .map_err(|err| format!("save_tx: {err}"))?;
            println!("SQLITE_TX_OPEN");
            std::io::stdout().flush()?;
            tokio::time::sleep(Duration::from_secs(300)).await;
            tx.commit().await?;
            println!("SQLITE_TX_COMMITTED");
        }
        // Commits the same work and then holds, so the parent can prove a
        // committed WAL survives SIGKILL while the connection is still open.
        "wal-commit-and-hold" => {
            let tx = backend.begin_immediate_transaction().await?;
            tx.execute("INSERT INTO crash_wal (id) VALUES ('committed')")
                .await?;
            let message = OutboxMessage::new("wal-crash", "OrderCreated", b"{}".to_vec());
            backend
                .save_tx(&tx, message)
                .await
                .map_err(|err| format!("save_tx: {err}"))?;
            tx.commit().await?;
            println!("SQLITE_TX_COMMITTED");
            std::io::stdout().flush()?;
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
        other => {
            eprintln!("Unknown sqlite action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_outbox(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_url = get_arg(args, "--db-url").expect("--db-url required");
    let config = DatabaseConfig::new(&db_url).with_max_connections(5);
    let backend = PostgresBackend::connect(&config).await?;
    let pool = Arc::new(DatabasePool::new(backend, config));

    let lease_secs: u64 = get_arg(args, "--lease-secs")
        .unwrap_or_else(|| "1".into())
        .parse()?;

    match action {
        "tx-commit-and-crash" => {
            let payload = get_arg(args, "--payload")
                .unwrap_or_else(|| "{\"event\":\"order_created\"}".into());
            let outbox_id = uuid::Uuid::new_v4().to_string();
            let saved_id = outbox_id.clone();
            let pool_ref = Arc::clone(&pool);

            let msg_id = outbox_id.clone();

            pool.transaction(|tx| async move {
                // Business state table
                tx.execute(CRASH_ORDERS_TABLE).await?;
                tx.execute_params(
                    "INSERT INTO crash_test_orders (id, amount) VALUES ($1, 100)",
                    &[DbValue::Text(saved_id.clone())],
                )
                .await?;
                // Enlist outbox message in the same atomic transaction
                let outbox_msg = OutboxMessage::new(msg_id, "OrderCreated", payload.into_bytes());
                pool_ref.save_tx(&tx, outbox_msg).await.map_err(|e| {
                    rume::persistence::PersistenceError::TransactionError(e.to_string())
                })?;
                Ok::<_, rume::persistence::PersistenceError>(())
            })
            .await?;

            println!("TX_COMMITTED:{}", outbox_id);
            std::io::stdout().flush()?;
            // Crash immediately after committing transaction before any relay can process
            std::process::exit(137);
        }
        "claim-and-hold" => {
            let batch = pool
                .claim_pending_with_lease(1, lease_secs.saturating_mul(1000))
                .await?;
            if let Some(msg) = batch.first() {
                println!("OUTBOX_CLAIMED:{}", msg.id);
                std::io::stdout().flush()?;
                // Hold lease until killed by parent (SIGKILL)
                tokio::time::sleep(Duration::from_secs(300)).await;
            } else {
                eprintln!("No pending outbox message to claim");
                std::process::exit(2);
            }
        }
        "relay-recover" => {
            let relay_config = OutboxRelayConfig {
                lease_duration_ms: lease_secs.saturating_mul(1000),
                batch_size: 10,
                poll_interval: Duration::from_millis(50),
                max_retries: 3,
                ..Default::default()
            };
            let relay =
                OutboxRelay::new(Arc::clone(&pool), |_msg: &OutboxMessage| async { Ok(()) })
                    .with_config(relay_config);
            let poll_result = relay.poll_and_dispatch(10).await?;

            println!("OUTBOX_RECOVERED:published={}", poll_result.published);
            std::io::stdout().flush()?;
        }
        other => {
            eprintln!("Unknown outbox action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_leader(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let redis_url = get_arg(args, "--redis-url").expect("--redis-url required");
    let backend = rume::cache::redis::RedisCacheBackend::new(&redis_url)?;
    let role = get_arg(args, "--role").unwrap_or_else(|| "crash-cluster".into());
    let prefix = get_arg(args, "--prefix").unwrap_or_else(|| "test:crash:leader:".into());
    let identity = get_arg(args, "--identity").unwrap_or_else(|| "leader-process-a".into());
    let ttl_ms: u64 = get_arg(args, "--ttl-ms")
        .unwrap_or_else(|| "500".into())
        .parse()?;
    let ttl = Duration::from_millis(ttl_ms);

    let elector = rume::coordination::RedisLeaderElector::new(backend.pool().clone())
        .try_with_prefix(prefix.clone())?;

    match action {
        "acquire-and-hold" => {
            match rume::coordination::LeaderElector::try_acquire(&elector, &role, &identity, ttl)
                .await?
            {
                Some(lease) => {
                    println!("LEADER_ACQUIRED:{}:{}", lease.candidate_id, lease.term);
                    std::io::stdout().flush()?;
                    tokio::time::sleep(Duration::from_secs(300)).await;
                }
                None => {
                    eprintln!("Failed to acquire leader lease: lock held");
                    std::process::exit(2);
                }
            }
        }
        "lock-acquire-and-hold" => {
            use rume::coordination::{DistributedLock, RedisDistributedLock};

            let resource = get_arg(args, "--resource").unwrap_or_else(|| "crash-lock".into());
            let lock = RedisDistributedLock::from_backend(&backend).try_with_prefix(prefix)?;
            match lock.acquire(&resource, ttl).await? {
                Some(guard) => {
                    println!("LOCK_ACQUIRED:{}:{}", guard.lease_id, guard.fencing_token);
                    std::io::stdout().flush()?;
                    tokio::time::sleep(Duration::from_secs(300)).await;
                }
                None => {
                    eprintln!("Failed to acquire distributed lock: held elsewhere");
                    std::process::exit(2);
                }
            }
        }
        "lock-takeover" => {
            use rume::coordination::{DistributedLock, RedisDistributedLock};

            let resource = get_arg(args, "--resource").unwrap_or_else(|| "crash-lock".into());
            let lock = RedisDistributedLock::from_backend(&backend).try_with_prefix(prefix)?;
            match lock.acquire(&resource, ttl).await? {
                Some(guard) => {
                    println!("LOCK_TAKEOVER:{}:{}", guard.lease_id, guard.fencing_token);
                    std::io::stdout().flush()?;
                    let _ = lock.release(guard).await;
                }
                None => {
                    eprintln!("Takeover failed; distributed lock still held");
                    std::process::exit(3);
                }
            }
        }
        "takeover" => {
            match rume::coordination::LeaderElector::try_acquire(&elector, &role, &identity, ttl)
                .await?
            {
                Some(lease) => {
                    println!("TAKEOVER_SUCCESS:{}:{}", lease.candidate_id, lease.term);
                    std::io::stdout().flush()?;
                }
                None => {
                    eprintln!("Takeover failed; leader lease still active or lock held");
                    std::process::exit(3);
                }
            }
        }
        other => {
            eprintln!("Unknown leader action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Workflow used by the crash harness to prove replay durability across a SIGKILL.
///
/// `reserve` is the step whose recorded result must survive; `charge` is the step the
/// child is killed in. The zero-duration sleep forces the first advance to commit the
/// `reserve` entry (suspended run) so the second advance replays it instead of running it.
#[derive(Debug, Serialize, Deserialize)]
struct CrashWorkflow {
    marker_path: String,
    /// Skips the recorded zero-duration sleep between the two steps, so both
    /// run in one advance and the crash lands mid-step-2.
    #[serde(default)]
    no_sleep: bool,
}

impl Workflow for CrashWorkflow {
    const NAME: &'static str = "crash.subprocess";
    type Output = String;

    async fn run(self, run: &Run) -> Result<String, WorkflowError> {
        let marker_path = self.marker_path.clone();
        let reserved = run
            .step("reserve", async move {
                append_marker(&marker_path, "workflow-forward:reserve");
                Ok::<_, WorkflowError>("reserved-42".to_string())
            })
            .await?;

        // Why: a recorded, already-elapsed sleep lets the first advance commit the
        // `reserve` entry as a suspended run before the crash-prone step starts.
        // The no-sleep variant proves the step entry is durable even when the
        // crash happens in the very next step of the same advance.
        if !self.no_sleep {
            run.sleep(Duration::ZERO).await?;
        }

        let marker_path = self.marker_path;
        run.step("charge", async move {
            append_marker(
                &marker_path,
                &format!("workflow-forward:charge-started:{reserved}"),
            );
            println!("WORKFLOW_STEP_STARTED:charge:{reserved}");
            let _ = std::io::stdout().flush();
            hold_current_step().await;
            Ok::<_, WorkflowError>(format!("charged:{reserved}"))
        })
        .await
    }
}

fn build_crash_saga() -> Saga<String> {
    Saga::new("crash.subprocess.saga")
        .step(
            "reserve",
            |ctx: &mut String| {
                let marker_path = ctx.clone();
                async move {
                    append_marker(&marker_path, "saga-forward:reserve");
                    Ok::<(), SagaError>(())
                }
            },
            |ctx: &mut String| {
                let marker_path = ctx.clone();
                async move {
                    append_marker(&marker_path, "saga-compensate:reserve");
                    Ok::<(), SagaError>(())
                }
            },
        )
        .step(
            "charge",
            |ctx: &mut String| {
                let marker_path = ctx.clone();
                async move {
                    append_marker(&marker_path, "saga-forward:charge-started");
                    println!("SAGA_STEP_STARTED:charge");
                    let _ = std::io::stdout().flush();
                    hold_current_step().await;
                    Ok::<(), SagaError>(())
                }
            },
            |_ctx: &mut String| async { Ok::<(), SagaError>(()) },
        )
}

async fn handle_workflow(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_url = get_arg(args, "--db-url").expect("--db-url required");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await?;
    let backend = PostgresBackend::from_pool(pool.clone());
    let store = SqlWorkflowStore::from_migrated(Arc::new(backend)).await?;
    let engine = Arc::new(Engine::new(store));

    match action {
        "start" | "start-no-sleep" => {
            let marker_path = get_arg(args, "--marker-path").expect("--marker-path required");
            let workflow = CrashWorkflow {
                marker_path,
                no_sleep: action == "start-no-sleep",
            };
            let id = engine.start(&workflow).await?;
            match engine.advance::<CrashWorkflow>(&id).await? {
                Advance::Suspended { .. } => println!("WORKFLOW_SUSPENDED:{id}"),
                Advance::Completed(output) => println!("WORKFLOW_COMPLETED:{output}"),
                Advance::Busy { .. } => println!("WORKFLOW_BUSY"),
                Advance::AlreadyFinished(status) => {
                    println!("WORKFLOW_FINISHED:{}", status.as_str())
                }
            }
            std::io::stdout().flush()?;
        }
        "advance" => {
            let run_id = get_arg(args, "--run-id").expect("--run-id required");
            let id = RunId::from(run_id);
            match engine.advance::<CrashWorkflow>(&id).await? {
                Advance::Suspended { .. } => println!("WORKFLOW_SUSPENDED"),
                Advance::Completed(output) => println!("WORKFLOW_COMPLETED:{output}"),
                Advance::Busy { .. } => println!("WORKFLOW_BUSY"),
                Advance::AlreadyFinished(status) => {
                    println!("WORKFLOW_FINISHED:{}", status.as_str())
                }
            }
            std::io::stdout().flush()?;
        }
        "crash-pending" => {
            // Simulates a process dying after the run row was created but
            // before its AdvanceJob was enqueued: the run is left Pending with
            // no wake time. `updated_at` is backdated past the recovery grace.
            let marker_path = get_arg(args, "--marker-path").expect("--marker-path required");
            let id = engine
                .start(&CrashWorkflow {
                    marker_path,
                    no_sleep: true,
                })
                .await?;
            sqlx::query(
                "UPDATE rume_workflow_runs \
                 SET status = 'pending', wake_at = NULL, updated_at = updated_at - 60000 \
                 WHERE id = $1",
            )
            .bind(id.as_str())
            .execute(&pool)
            .await?;
            println!("WORKFLOW_PENDING:{id}");
            std::io::stdout().flush()?;
            std::process::exit(137);
        }
        "recover" => {
            // The real recovery path: claim the stranded pending run, enqueue
            // its AdvanceJob, then execute it through the workflow worker.
            let queue = Arc::new(
                PostgresJobQueue::migrate_and_connect(&PostgresBackend::from_pool(pool.clone()))
                    .await?,
            );
            let scheduler: Arc<dyn rume::workflow::WorkflowScheduler> =
                Arc::new(QueueScheduler::new(Arc::clone(&queue)));
            let mut registry = WorkflowRegistry::new();
            registry.register::<CrashWorkflow>();
            let registry = Arc::new(registry);

            let recovery = WorkflowRecovery::new(Arc::clone(&engine), Arc::clone(&scheduler));
            let report = recovery.run_once(rume::time::now()).await?;
            println!(
                "RECOVERY_CLAIMED:{}:SCHEDULED:{}",
                report.claimed, report.scheduled
            );
            std::io::stdout().flush()?;

            let queued = queue
                .dequeue_for("crash-recovery-worker")
                .await?
                .expect("recovery must enqueue an advance job");
            let job: AdvanceJob = serde_json::from_slice(&queued.payload)?;
            let run_id = job.run_id.clone();
            let worker = WorkflowWorker::new(Arc::clone(&engine), registry, scheduler);
            let ctx = JobContext::new(queued.id.clone(), queued.attempt.max(1), 3);
            rume::jobs::JobHandler::handle(&worker, &ctx, job)
                .await
                .map_err(|err| format!("advance job failed: {err:?}"))?;
            queue
                .ack(
                    &queued.id,
                    queued.lease_token.as_ref().expect("lease token"),
                )
                .await?;
            let record = engine.store().load(&run_id).await?.expect("run record");
            println!("WORKFLOW_RECOVERED:{}", record.status.as_str());
            std::io::stdout().flush()?;
        }
        other => {
            eprintln!("Unknown workflow action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

async fn handle_saga(
    action: &str,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let db_url = get_arg(args, "--db-url").expect("--db-url required");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&db_url)
        .await?;
    let saga_id = get_arg(args, "--saga-id").expect("--saga-id required");
    let marker_path = get_arg(args, "--marker-path").expect("--marker-path required");
    let store = SqlSagaStore::postgres_migrated(pool).await?;
    let store: Arc<dyn SagaStore> = Arc::new(store);
    let saga = build_crash_saga().with_store(store);

    match action {
        "run-and-crash" => {
            saga.run_with_id(&saga_id, marker_path).await?;
            println!("SAGA_UNEXPECTED_COMPLETION");
            std::io::stdout().flush()?;
        }
        "resume" => {
            let report = saga.resume(&saga_id, marker_path).await?;
            println!(
                "SAGA_RESUMED:completed={}:compensated={}",
                report.completed_steps.join(","),
                report.compensated_steps.join(",")
            );
            std::io::stdout().flush()?;
        }
        "compensate-crashed" => {
            let report = saga.compensate_crashed(&saga_id, marker_path).await?;
            println!(
                "SAGA_COMPENSATED:completed={}:compensated={}",
                report.completed_steps.join(","),
                report.compensated_steps.join(",")
            );
            std::io::stdout().flush()?;
        }
        other => {
            eprintln!("Unknown saga action: {other}");
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Blocks until the parent creates `path`.
///
/// Used to sequence a stale worker's ack attempt strictly after another worker
/// reclaimed the job, without wall-clock sleeps.
async fn wait_for_marker(path: &str) {
    // Why: bound the wait so a lost marker fails the harness instead of
    // hanging the whole crash-recovery test run.
    const MARKER_TIMEOUT: Duration = Duration::from_secs(30);
    let deadline = tokio::time::Instant::now() + MARKER_TIMEOUT;
    while !std::path::Path::new(path).exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "marker file {path} did not appear within {MARKER_TIMEOUT:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Appends one marker line to the side-effect log used to detect step re-execution.
fn append_marker(path: &str, marker: &str) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open marker file");
    writeln!(file, "{marker}").expect("write marker");
    file.flush().expect("flush marker");
}

/// How long a crash-prone step should hold before completing.
///
/// The parent sets `RUME_CRASH_STEP_HOLD_MS` per child: a large value makes the child
/// hang until SIGKILL, zero lets the recovery child finish the same step.
fn step_hold() -> Duration {
    std::env::var("RUME_CRASH_STEP_HOLD_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or_default()
}

async fn hold_current_step() {
    let hold = step_hold();
    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }
}

fn get_arg(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|idx| args.get(idx + 1).cloned())
}

#[cfg(test)]
mod tests {
    use super::get_arg;

    fn args(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|arg| (*arg).to_string()).collect()
    }

    #[test]
    fn get_arg_reads_the_value_after_the_flag() {
        let args = args(&["--db-url", "postgres://db", "--lease-ms", "400"]);
        assert_eq!(get_arg(&args, "--db-url").as_deref(), Some("postgres://db"));
        assert_eq!(get_arg(&args, "--lease-ms").as_deref(), Some("400"));
    }

    #[test]
    fn get_arg_returns_none_for_missing_or_dangling_flags() {
        let args = args(&["--db-url", "postgres://db", "--lease-ms"]);
        assert_eq!(get_arg(&args, "--worker-id"), None);
        // A flag without a following value must not panic or wrap around.
        assert_eq!(get_arg(&args, "--lease-ms"), None);
    }
}
