//! Subprocess crash resilience and recovery integration test suite.
//!
//! Executes real child processes against PostgreSQL and Redis, abruptly terminates them
//! using OS-level process kills (`child.kill()`), and verifies that subsequent processes
//! cleanly recover abandoned job leases, expired outbox claims, and coordination locks.

#![cfg(all(feature = "postgres", feature = "redis"))]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// RAII guard ensuring a spawned `rume-crash` child process is terminated and reaped
/// even if a test assertion panics before explicit `kill()` (`RC-40`).
struct ChildGuard(Child);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(child)
    }

    fn kill_and_wait(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl std::ops::Deref for ChildGuard {
    type Target = Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

use rume::jobs::{Job, JobQueue, PostgresJobQueue, RetryPolicy};
use serde::{Deserialize, Serialize};

use crate::common;

#[derive(Debug, Serialize, Deserialize)]
struct CrashTestJob {
    job_id: String,
    value: i64,
}

impl Job for CrashTestJob {
    const NAME: &'static str = "CrashTestJob";

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            initial_backoff_ms: 100,
            max_backoff_ms: 500,
            backoff_factor: 2.0,
        }
    }
}

fn crash_harness_binary() -> std::path::PathBuf {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    static BUILT_BIN: OnceLock<PathBuf> = OnceLock::new();

    // Why: `rume-crash` was extracted out of `crates/core` into its own `publish = false`
    // workspace crate (`crates/crash`), so Cargo does not set
    // `CARGO_BIN_EXE_rume-crash` when running `rume` container tests.
    // `OnceLock` compiles the harness once per test binary invocation into the active
    // `target/<profile>` directory so parallel tests do not race on builds.
    if let Ok(bin) = std::env::var("CARGO_BIN_EXE_rume-crash") {
        return PathBuf::from(bin);
    }

    BUILT_BIN
        .get_or_init(|| {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let mut cmd = Command::new(cargo);
            cmd.current_dir(&workspace_root).args([
                "build",
                "-p",
                "rume-crash",
                "--bin",
                "rume-crash",
                "--message-format=json-render-diagnostics",
            ]);
            if !cfg!(debug_assertions) {
                cmd.arg("--release");
            }

            let output = cmd.output().expect("invoke cargo build for rume-crash");
            assert!(
                output.status.success(),
                "cargo build -p rume-crash failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );

            // Why: parsing Cargo's JSON artifact stream returns the exact executable path
            // produced by the nested build, even when the outer test invocation used a
            // custom `--target-dir` that the nested `cargo build` does not inherit.
            let stdout = String::from_utf8_lossy(&output.stdout);
            let bin_path = stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|msg| {
                    msg.get("reason").and_then(|v| v.as_str()) == Some("compiler-artifact")
                })
                .filter(|msg| {
                    msg.get("target")
                        .and_then(|t| t.get("name"))
                        .and_then(|n| n.as_str())
                        == Some("rume-crash")
                })
                .filter_map(|msg| {
                    msg.get("executable")
                        .and_then(|e| e.as_str())
                        .map(PathBuf::from)
                })
                .next_back()
                .expect("cargo build did not report a rume-crash executable artifact");

            assert!(
                bin_path.is_file(),
                "expected rume-crash binary at {}",
                bin_path.display()
            );
            bin_path
        })
        .clone()
}

#[tokio::test]
async fn test_process_crash_during_worker_execution_and_recovery() {
    let _pg = common::containers::shared_postgres().await;
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");

    let queue = PostgresJobQueue::connect_and_migrate(pool.clone())
        .await
        .expect("schema initialized");

    // 1. Enqueue durable job
    let job_id = queue
        .enqueue(CrashTestJob {
            job_id: "tx_subproc_1".into(),
            value: 42,
        })
        .await
        .expect("enqueue job");

    let bin = crash_harness_binary();

    // 2. Spawn Child Process A to claim the job and hold the lease
    let mut child_a = ChildGuard::new(
        Command::new(&bin)
            .arg("worker")
            .arg("claim-and-hold")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--lease-ms")
            .arg("400")
            .arg("--worker-id")
            .arg("worker-process-a")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn process a"),
    );

    let stdout_a = child_a.stdout.take().expect("capture child a stdout");
    let mut reader_a = BufReader::new(stdout_a);
    let mut line = String::new();

    // Wait until Process A claims the job and is actively holding the lease
    reader_a
        .read_line(&mut line)
        .expect("read line from child a");
    assert!(
        line.starts_with("CLAIM_ACQUIRED:"),
        "expected CLAIM_ACQUIRED, got: {line}"
    );

    // 3. Abruptly kill Process A (simulating SIGKILL / crash)
    child_a.kill_and_wait();

    // 4. Expire the 400ms lease deterministically by backdating the job row
    // instead of sleeping past it.
    sqlx::query("UPDATE rume_jobs SET lease_expires_at = 0 WHERE id = $1")
        .bind(&job_id)
        .execute(&pool)
        .await
        .expect("expire crashed worker lease");

    // 5. Spawn Child Process B to recover and complete the job
    let output_b = Command::new(&bin)
        .arg("worker")
        .arg("recover-worker")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--worker-id")
        .arg("worker-process-b")
        .output()
        .expect("execute process b");

    assert!(
        output_b.status.success(),
        "process b should exit successfully: {:?}",
        String::from_utf8_lossy(&output_b.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&output_b.stdout);
    assert!(
        stdout_b.contains(&format!("JOB_ACKED:{job_id}")),
        "process b must ack recovered job: {stdout_b}"
    );

    // 6. Verify in database that job is marked completed
    let row: (String,) = sqlx::query_as("SELECT status FROM rume_jobs WHERE id = $1")
        .bind(&job_id)
        .fetch_one(&pool)
        .await
        .expect("fetch job status");

    assert_eq!(row.0, "completed", "job must be completed after recovery");
}

#[tokio::test]
async fn test_process_crash_after_business_tx_and_outbox_recovery() {
    let _pg = common::containers::shared_postgres().await;
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");

    // Initialize core schema
    let backend = rume::persistence::postgres::PostgresBackend::from_pool(pool.clone());
    let migrator = rume::persistence::migration::Migrator::new()
        .add_migrations(rume::persistence::migration::core_migrations(
            rume::persistence::SqlDialect::Postgres,
        ))
        .add_migrations(rume::persistence::migration::audit_migrations(
            rume::persistence::SqlDialect::Postgres,
        ));
    migrator
        .run_pending(&backend)
        .await
        .expect("core migrations");

    let bin = crash_harness_binary();

    // 1. Process A commits business transaction + outbox message, then crashes with exit(137)
    let output_a = Command::new(&bin)
        .arg("outbox")
        .arg("tx-commit-and-crash")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--lease-secs")
        .arg("1")
        .output()
        .expect("run process a");

    // Exit code 137 verifies the process exited abruptly
    assert_eq!(
        output_a.status.code(),
        Some(137),
        "process a must exit with code 137 (simulated crash)"
    );

    // Verify business state was committed despite crash
    let order_count: (i64,) = sqlx::query_as("SELECT count(*) FROM crash_test_orders")
        .fetch_one(&pool)
        .await
        .expect("query crash_test_orders");
    assert_eq!(order_count.0, 1, "business transaction must be committed");

    // 2. Process A2 claims the outbox message, then gets killed via SIGKILL
    let mut child_a2 = ChildGuard::new(
        Command::new(&bin)
            .arg("outbox")
            .arg("claim-and-hold")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--lease-secs")
            .arg("1")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn process a2"),
    );

    let stdout_a2 = child_a2.stdout.take().expect("capture child a2 stdout");
    let mut reader_a2 = BufReader::new(stdout_a2);
    let mut line = String::new();
    reader_a2
        .read_line(&mut line)
        .expect("read line from child a2");
    assert!(
        line.starts_with("OUTBOX_CLAIMED:"),
        "expected OUTBOX_CLAIMED, got: {line}"
    );

    // Terminate Process A2 abruptly
    child_a2.kill_and_wait();

    // 3. Expire the 1-second outbox lease deterministically by backdating the
    // in-flight claim instead of sleeping past it.
    sqlx::query("UPDATE rume_outbox SET lease_expires_at = 0 WHERE status = 'inflight'")
        .execute(&pool)
        .await
        .expect("expire outbox lease");

    // 4. Process B recovers expired outbox claim and dispatches it
    let output_b = Command::new(&bin)
        .arg("outbox")
        .arg("relay-recover")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--lease-secs")
        .arg("1")
        .output()
        .expect("run process b");

    assert!(
        output_b.status.success(),
        "process b must exit 0: {:?}",
        String::from_utf8_lossy(&output_b.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&output_b.stdout);
    assert!(
        stdout_b.contains("OUTBOX_RECOVERED:published=1"),
        "relay must publish recovered message: {stdout_b}"
    );

    // 5. Verify outbox table reflects published status
    let outbox_status: (String,) = sqlx::query_as("SELECT status FROM rume_outbox LIMIT 1")
        .fetch_one(&pool)
        .await
        .expect("query outbox status");
    assert_eq!(
        outbox_status.0, "published",
        "outbox message must be published"
    );
}

#[tokio::test]
async fn test_process_crash_distributed_leader_takeover() {
    use rume::cache::redis::RedisCacheBackend;
    use rume::coordination::{LeaderElector, RedisLeaderElector};

    let _redis = common::containers::shared_redis().await;
    let redis_url = common::containers::shared_redis_url().await;

    let bin = crash_harness_binary();
    let prefix = format!("test:crash:leader:{}:", uuid::Uuid::new_v4().simple());
    let role = "worker-coordinator";

    // Initialize test-side Rume elector to observe and verify coordination state
    let backend = RedisCacheBackend::new(&redis_url).expect("connect redis");
    let test_elector = RedisLeaderElector::new(backend.pool().clone())
        .try_with_prefix(prefix.clone())
        .expect("valid leader prefix");

    // 1. Process A acquires leader lease through Rume with 600ms TTL
    let mut child_a = ChildGuard::new(
        Command::new(&bin)
            .arg("leader")
            .arg("acquire-and-hold")
            .arg("--redis-url")
            .arg(&redis_url)
            .arg("--prefix")
            .arg(&prefix)
            .arg("--role")
            .arg(role)
            .arg("--ttl-ms")
            .arg("600")
            .arg("--identity")
            .arg("leader-node-a")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn child a"),
    );

    let stdout_a = child_a.stdout.take().expect("capture child a stdout");
    let mut reader_a = BufReader::new(stdout_a);
    let mut line = String::new();
    reader_a
        .read_line(&mut line)
        .expect("read line from child a");
    assert!(
        line.starts_with("LEADER_ACQUIRED:leader-node-a:"),
        "child a must output LEADER_ACQUIRED with term: {line}"
    );

    // Parse election term obtained by Process A
    let term_a: u64 = line
        .trim()
        .strip_prefix("LEADER_ACQUIRED:leader-node-a:")
        .expect("extract term_a")
        .parse()
        .expect("valid u64 term");
    assert!(term_a >= 1, "term must be positive integer");

    // Verify Process A is active leader via Rume framework elector
    let initial_leader = test_elector
        .get_leader(role)
        .await
        .expect("get_leader")
        .expect("leader must exist");
    assert_eq!(initial_leader.candidate_id, "leader-node-a");
    assert_eq!(initial_leader.term, term_a);

    // 2. Kill Process A abruptly via OS SIGKILL
    child_a.kill_and_wait();

    // 3. Wait for the 600ms TTL to expire by polling the leader record rather
    // than sleeping a fixed 700ms.
    let elector_ref = &test_elector;
    let expired = common::containers::wait_until(Duration::from_secs(3), move || async move {
        elector_ref
            .get_leader(role)
            .await
            .expect("get_leader")
            .is_none()
    })
    .await;
    assert!(
        expired,
        "leader lease must expire after Process A is killed"
    );

    // 4. Process B takes over leadership through Rume
    let output_b = Command::new(&bin)
        .arg("leader")
        .arg("takeover")
        .arg("--redis-url")
        .arg(&redis_url)
        .arg("--prefix")
        .arg(&prefix)
        .arg("--role")
        .arg(role)
        .arg("--ttl-ms")
        .arg("600")
        .arg("--identity")
        .arg("leader-node-b")
        .output()
        .expect("run process b");

    assert!(
        output_b.status.success(),
        "process b must succeed in takeover: {:?}",
        String::from_utf8_lossy(&output_b.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&output_b.stdout);
    assert!(
        stdout_b.contains("TAKEOVER_SUCCESS:leader-node-b:"),
        "process b must output TAKEOVER_SUCCESS with term: {stdout_b}"
    );

    // Parse election term obtained by Process B
    let term_b: u64 = stdout_b
        .lines()
        .find(|l| l.starts_with("TAKEOVER_SUCCESS:leader-node-b:"))
        .expect("find takeover line")
        .strip_prefix("TAKEOVER_SUCCESS:leader-node-b:")
        .expect("extract term_b")
        .parse()
        .expect("valid u64 term");

    // 5. Assert strictly monotonic election term increment across process crashes
    assert!(
        term_b > term_a,
        "new leader must receive strictly greater election term: term_b={term_b} > term_a={term_a}"
    );

    // 6. Verify through Rume framework that Process B is the confirmed leader
    let current_leader = test_elector
        .get_leader(role)
        .await
        .expect("get_leader after takeover")
        .expect("leader must exist");
    assert_eq!(current_leader.candidate_id, "leader-node-b");
    assert_eq!(current_leader.term, term_b);

    // 7. Verify stale-owner behavior: a resurrection of Process A cannot renew leadership
    let stale_renewal = test_elector
        .renew(role, "leader-node-a", Duration::from_millis(600))
        .await
        .expect("renewal query succeeds");
    assert!(
        stale_renewal.is_none(),
        "stale owner Process A must be rejected after Process B took over with term {term_b}"
    );
}

#[tokio::test]
async fn test_raw_redis_ttl_lock_recovery() {
    let _redis = common::containers::shared_redis().await;
    let redis_url = common::containers::shared_redis_url().await;
    let client = redis::Client::open(redis_url).expect("redis client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connection");

    let key = format!("test:crash:raw_lock:{}", uuid::Uuid::new_v4());

    // Acquire lock with 300ms TTL
    let acquired: bool = redis::cmd("SET")
        .arg(&key)
        .arg("node-1")
        .arg("NX")
        .arg("PX")
        .arg(300)
        .query_async(&mut conn)
        .await
        .unwrap_or(false);
    assert!(acquired, "initial lock acquisition succeeds");

    // Another node fails immediately
    let failed: bool = redis::cmd("SET")
        .arg(&key)
        .arg("node-2")
        .arg("NX")
        .arg("PX")
        .arg(300)
        .query_async(&mut conn)
        .await
        .unwrap_or(false);
    assert!(!failed, "competing lock acquisition is rejected");

    // Poll until the 300ms TTL expires and node 2 can take the lock, instead of
    // sleeping a fixed 400ms.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut recovered = false;
    while tokio::time::Instant::now() < deadline {
        // Node 2 acquires after node 1's simulated crash / TTL expiration.
        recovered = redis::cmd("SET")
            .arg(&key)
            .arg("node-2")
            .arg("NX")
            .arg("PX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap_or(false);
        if recovered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(recovered, "lock recovery after TTL expiration succeeds");
}

fn marker_count(path: &std::path::Path, needle: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == needle)
        .count()
}

fn marker_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("rume-crash-{label}-{}.log", uuid::Uuid::new_v4()))
}

#[tokio::test]
async fn test_process_crash_mid_workflow_step_and_replay_recovery() {
    let _pg = common::containers::shared_postgres().await;
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let marker = marker_path("workflow");
    let marker_arg = marker.to_string_lossy().to_string();

    // 1. Process A runs the first advance: `reserve` is recorded and the run
    //    suspends on the zero-duration sleep, committing the step entry.
    let output_a = Command::new(&bin)
        .arg("workflow")
        .arg("start")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--marker-path")
        .arg(&marker_arg)
        .output()
        .expect("run workflow start");
    assert!(
        output_a.status.success(),
        "workflow start must succeed: {:?}",
        String::from_utf8_lossy(&output_a.stderr)
    );
    let stdout_a = String::from_utf8_lossy(&output_a.stdout);
    let run_id = stdout_a
        .lines()
        .find_map(|line| line.strip_prefix("WORKFLOW_SUSPENDED:"))
        .unwrap_or_else(|| panic!("expected WORKFLOW_SUSPENDED, got: {stdout_a}"))
        .to_string();
    assert_eq!(
        marker_count(&marker, "workflow-forward:reserve"),
        1,
        "reserve must execute exactly once in the first advance"
    );

    // 2. Process B advances: `reserve` is replayed from the journal (no side
    //    effect), then `charge` starts and is SIGKILLed while holding.
    let mut child_b = ChildGuard::new(
        Command::new(&bin)
            .arg("workflow")
            .arg("advance")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--run-id")
            .arg(&run_id)
            .env("RUME_CRASH_STEP_HOLD_MS", "300000")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn workflow advance"),
    );
    let stdout_b = child_b.stdout.take().expect("capture child b stdout");
    let mut reader_b = BufReader::new(stdout_b);
    let mut line = String::new();
    reader_b
        .read_line(&mut line)
        .expect("read line from workflow child");
    assert!(
        line.starts_with("WORKFLOW_STEP_STARTED:charge:reserved-42"),
        "charge must replay the persisted reserve value, got: {line}"
    );
    child_b.kill_and_wait();

    // Crash point proof: reserve was not re-executed, charge did not commit.
    assert_eq!(
        marker_count(&marker, "workflow-forward:reserve"),
        1,
        "replay must not re-execute the persisted reserve step"
    );
    assert_eq!(
        marker_count(&marker, "workflow-forward:charge-started:reserved-42"),
        1,
        "charge must have started exactly once in the crashed child"
    );
    let (status, entries): (String, String) =
        sqlx::query_as("SELECT status, entries FROM rume_workflow_runs WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("query workflow run");
    assert_eq!(status, "sleeping", "crashed advance must not commit");
    assert!(
        entries.contains("reserve"),
        "reserve entry must survive the crash: {entries}"
    );
    assert!(
        !entries.contains("charge"),
        "the killed charge step must not be committed: {entries}"
    );

    // 3. Deterministically expire the abandoned advance lease using DB-clock
    //    backdating instead of sleeping for the default 300s lease.
    sqlx::query("UPDATE rume_workflow_runs SET leased_until = 0 WHERE id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("expire workflow lease");

    // 4. Process C reclaims the run and completes it: reserve replays, charge
    //    runs again (at-least-once) and finishes.
    let output_c = Command::new(&bin)
        .arg("workflow")
        .arg("advance")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--run-id")
        .arg(&run_id)
        .env("RUME_CRASH_STEP_HOLD_MS", "0")
        .output()
        .expect("run workflow recovery advance");
    assert!(
        output_c.status.success(),
        "workflow recovery must succeed: {:?}",
        String::from_utf8_lossy(&output_c.stderr)
    );
    let stdout_c = String::from_utf8_lossy(&output_c.stdout);
    assert!(
        stdout_c.contains("WORKFLOW_COMPLETED:charged:reserved-42"),
        "recovered advance must complete with the replayed state: {stdout_c}"
    );
    assert_eq!(
        marker_count(&marker, "workflow-forward:reserve"),
        1,
        "reserve must still have executed exactly once across the crash"
    );

    let (status, entries, output): (String, String, Option<Vec<u8>>) =
        sqlx::query_as("SELECT status, entries, output FROM rume_workflow_runs WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("query recovered workflow run");
    assert_eq!(status, "completed");
    assert!(entries.contains("reserve") && entries.contains("charge"));
    let output: String =
        serde_json::from_slice(output.as_deref().expect("completed run has output"))
            .expect("workflow output is JSON");
    assert_eq!(output, "charged:reserved-42");

    let _ = std::fs::remove_file(&marker);
}

#[tokio::test]
async fn test_process_crash_mid_saga_step_and_resume_recovery() {
    let _pg = common::containers::shared_postgres().await;
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let saga_id = format!("saga-resume-{}", uuid::Uuid::new_v4());
    let marker = marker_path("saga-resume");
    let marker_arg = marker.to_string_lossy().to_string();

    // 1. Process A executes `reserve`, persists it, then starts `charge` and is
    //    SIGKILLed while the step is in flight.
    let mut child_a = ChildGuard::new(
        Command::new(&bin)
            .arg("saga")
            .arg("run-and-crash")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--saga-id")
            .arg(&saga_id)
            .arg("--marker-path")
            .arg(&marker_arg)
            .env("RUME_CRASH_STEP_HOLD_MS", "300000")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn saga run"),
    );
    let stdout_a = child_a.stdout.take().expect("capture saga child stdout");
    let mut reader_a = BufReader::new(stdout_a);
    let mut line = String::new();
    reader_a
        .read_line(&mut line)
        .expect("read line from saga child");
    assert!(
        line.starts_with("SAGA_STEP_STARTED:charge"),
        "saga must reach charge before the crash, got: {line}"
    );
    child_a.kill_and_wait();

    // Crash point proof: the completed step and the in-flight step are durable.
    let (status, completed, claim_token): (String, String, Option<String>) = sqlx::query_as(
        "SELECT status_json, completed_steps_json, claim_token FROM rume_sagas WHERE saga_id = $1",
    )
    .bind(&saga_id)
    .fetch_one(&pool)
    .await
    .expect("query crashed saga");
    assert!(status.contains("Running"), "unexpected status: {status}");
    assert!(
        completed.contains("reserve"),
        "reserve must be persisted: {completed}"
    );
    assert!(
        claim_token.is_some(),
        "crashed process must still hold the execution claim"
    );
    assert_eq!(marker_count(&marker, "saga-forward:reserve"), 1);
    assert_eq!(marker_count(&marker, "saga-forward:charge-started"), 1);
    assert_eq!(marker_count(&marker, "saga-compensate:reserve"), 0);

    // 2. Expire the abandoned claim deterministically.
    sqlx::query("UPDATE rume_sagas SET claim_expires_at = 0 WHERE saga_id = $1")
        .bind(&saga_id)
        .execute(&pool)
        .await
        .expect("expire saga claim");

    // 3. Process B resumes forward: reserve is skipped, charge completes.
    let output_b = Command::new(&bin)
        .arg("saga")
        .arg("resume")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--saga-id")
        .arg(&saga_id)
        .arg("--marker-path")
        .arg(&marker_arg)
        .env("RUME_CRASH_STEP_HOLD_MS", "0")
        .output()
        .expect("run saga resume");
    assert!(
        output_b.status.success(),
        "saga resume must succeed: {:?}",
        String::from_utf8_lossy(&output_b.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&output_b.stdout);
    assert!(
        stdout_b.contains("SAGA_RESUMED:completed=reserve,charge:compensated="),
        "resume must finish the remaining step: {stdout_b}"
    );

    // Invariants: no forward step re-executed, terminal Success, no compensation.
    assert_eq!(marker_count(&marker, "saga-forward:reserve"), 1);
    assert_eq!(marker_count(&marker, "saga-forward:charge-started"), 2);
    assert_eq!(marker_count(&marker, "saga-compensate:reserve"), 0);
    let (status, completed, compensated, terminal): (String, String, String, bool) =
        sqlx::query_as(
            "SELECT status_json, completed_steps_json, compensated_steps_json, is_terminal \
             FROM rume_sagas WHERE saga_id = $1",
        )
        .bind(&saga_id)
        .fetch_one(&pool)
        .await
        .expect("query resumed saga");
    assert!(terminal, "resumed saga must be terminal");
    assert!(status.contains("Success"), "unexpected status: {status}");
    assert!(completed.contains("reserve") && completed.contains("charge"));
    assert!(
        !compensated.contains("reserve"),
        "successful resume must not compensate: {compensated}"
    );

    let _ = std::fs::remove_file(&marker);
}

#[tokio::test]
async fn test_process_crash_mid_saga_step_and_compensation_recovery() {
    let _pg = common::containers::shared_postgres().await;
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let saga_id = format!("saga-compensate-{}", uuid::Uuid::new_v4());
    let marker = marker_path("saga-compensate");
    let marker_arg = marker.to_string_lossy().to_string();

    // 1. Same crash point as the resume test: reserve persisted, charge killed.
    let mut child_a = ChildGuard::new(
        Command::new(&bin)
            .arg("saga")
            .arg("run-and-crash")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--saga-id")
            .arg(&saga_id)
            .arg("--marker-path")
            .arg(&marker_arg)
            .env("RUME_CRASH_STEP_HOLD_MS", "300000")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn saga run"),
    );
    let stdout_a = child_a.stdout.take().expect("capture saga child stdout");
    let mut reader_a = BufReader::new(stdout_a);
    let mut line = String::new();
    reader_a
        .read_line(&mut line)
        .expect("read line from saga child");
    assert!(
        line.starts_with("SAGA_STEP_STARTED:charge"),
        "saga must reach charge before the crash, got: {line}"
    );
    child_a.kill_and_wait();

    // 2. Expire the abandoned claim.
    sqlx::query("UPDATE rume_sagas SET claim_expires_at = 0 WHERE saga_id = $1")
        .bind(&saga_id)
        .execute(&pool)
        .await
        .expect("expire saga claim");

    // 3. Process B forces rollback of the crashed run: the persisted step is
    //    compensated and the saga reaches a terminal compensated status.
    let output_b = Command::new(&bin)
        .arg("saga")
        .arg("compensate-crashed")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--saga-id")
        .arg(&saga_id)
        .arg("--marker-path")
        .arg(&marker_arg)
        .env("RUME_CRASH_STEP_HOLD_MS", "0")
        .output()
        .expect("run saga compensation");
    assert!(
        output_b.status.success(),
        "saga compensation must succeed: {:?}",
        String::from_utf8_lossy(&output_b.stderr)
    );
    let stdout_b = String::from_utf8_lossy(&output_b.stdout);
    assert!(
        stdout_b.contains("SAGA_COMPENSATED:completed=reserve:compensated=reserve"),
        "compensation must report the recovered step: {stdout_b}"
    );

    // Invariants: forward reserve ran once, its compensation ran once, and the
    // in-flight charge step was never committed.
    assert_eq!(marker_count(&marker, "saga-forward:reserve"), 1);
    assert_eq!(marker_count(&marker, "saga-forward:charge-started"), 1);
    assert_eq!(marker_count(&marker, "saga-compensate:reserve"), 1);
    let (status, completed, compensated, terminal): (String, String, String, bool) =
        sqlx::query_as(
            "SELECT status_json, completed_steps_json, compensated_steps_json, is_terminal \
             FROM rume_sagas WHERE saga_id = $1",
        )
        .bind(&saga_id)
        .fetch_one(&pool)
        .await
        .expect("query compensated saga");
    assert!(terminal, "compensated saga must be terminal");
    assert!(
        status.contains("Compensated"),
        "unexpected status: {status}"
    );
    assert_eq!(completed, r#"["reserve"]"#);
    assert_eq!(compensated, r#"["reserve"]"#);

    let _ = std::fs::remove_file(&marker);
}
