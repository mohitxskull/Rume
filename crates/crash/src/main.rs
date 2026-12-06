//! Subprocess crash and recovery harness for production failure qualification.
//!
//! Spawns dedicated child processes that perform transactional persistence, durable outbox
//! claims, or worker job leases, and then either hang (for external SIGKILL) or abruptly exit
//! (`exit(137)`) without executing drop handlers, in-memory cleanup, or graceful drain.

#![forbid(unsafe_code)]

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use rume::jobs::{JobQueue, PostgresJobQueue};
use rume::outbox::{
    OutboxMessage, OutboxRelay, OutboxRelayConfig, OutboxRepository, TransactionalOutbox,
};
use rume::persistence::DatabaseTransaction;
use rume::persistence::DbValue;
use rume::persistence::config::DatabaseConfig;
use rume::persistence::pool::DatabasePool;
use rume::persistence::postgres::PostgresBackend;
use rume::workflow::saga::{Saga, SagaError, SagaStore, SqlSagaStore};
use rume::workflow::{
    Advance, Engine, Error as WorkflowError, Run, RunId, SqlWorkflowStore, Workflow,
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
    let queue = PostgresJobQueue::connect_and_migrate(pool.clone())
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
            println!("ZOMBIE_CLAIMED:{}:{}", job.id, token);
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
    let backend = PostgresBackend::from_pool(pool);
    let store = SqlWorkflowStore::from_migrated(Arc::new(backend)).await?;
    let engine = Engine::new(store);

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
    while !std::path::Path::new(path).exists() {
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
