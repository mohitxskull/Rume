//! Subprocess crash resilience and recovery integration test suite.
//!
//! Executes real child processes against PostgreSQL and Redis, abruptly terminates them
//! using OS-level process kills (`child.kill()`), and verifies that subsequent processes
//! cleanly recover abandoned job leases, expired outbox claims, and coordination locks.

#![cfg(all(feature = "postgres", feature = "redis"))]

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

/// RAII guard ensuring a spawned `rume-crash` child process is terminated and reaped
/// even if a test assertion panics before explicit `kill()` (`RC-40`).
struct ChildGuard(Child);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(child)
    }

    async fn kill_and_wait(&mut self) {
        let _ = self.0.kill().await;
        let _ = self.0.wait().await;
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
        // `Drop` cannot await; start the kill and let the runtime reap it.
        let _ = self.0.start_kill();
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
    use std::path::PathBuf;

    // The CI containers job (and local `cargo nextest run --profile containers`)
    // prebuilds the harness and exports this path; a nested `cargo build` inside
    // every nextest process was the old, slow path.
    let bin = std::env::var_os("CARGO_BIN_EXE_rume-crash").unwrap_or_else(|| {
        panic!(
            "missing CARGO_BIN_EXE_rume-crash: run `cargo build -p rume-crash --bin rume-crash` first"
        )
    });
    let bin = PathBuf::from(bin);
    assert!(
        bin.is_file(),
        "CARGO_BIN_EXE_rume-crash points at a missing file: {}",
        bin.display()
    );
    bin
}

#[tokio::test]
async fn test_process_crash_during_worker_execution_and_recovery() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");

    let queue = PostgresJobQueue::migrate_and_connect(
        &rume::persistence::PostgresBackend::from_pool(pool.clone()),
    )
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
    tokio::time::timeout(Duration::from_secs(30), reader_a.read_line(&mut line))
        .await
        .expect("timed out waiting for child output")
        .expect("read line from child a");
    assert!(
        line.starts_with("CLAIM_ACQUIRED:"),
        "expected CLAIM_ACQUIRED, got: {line}"
    );

    // 3. Abruptly kill Process A (simulating SIGKILL / crash)
    child_a.kill_and_wait().await;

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
        .await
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
async fn test_zombie_worker_stale_ack_is_fenced() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");

    let queue = PostgresJobQueue::migrate_and_connect(
        &rume::persistence::PostgresBackend::from_pool(pool.clone()),
    )
    .await
    .expect("schema initialized");

    let job_id = queue
        .enqueue(CrashTestJob {
            job_id: "zombie_ack".into(),
            value: 1,
        })
        .await
        .expect("enqueue job");

    let bin = crash_harness_binary();
    let marker = marker_file("zombie");
    let marker_arg = marker.path().to_string_lossy().to_string();

    // Worker A claims the job, then blocks until the parent reclaims it.
    let mut zombie = ChildGuard::new(
        Command::new(&bin)
            .arg("worker")
            .arg("zombie-ack-stale-token")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--lease-ms")
            .arg("400")
            .arg("--worker-id")
            .arg("zombie-worker-a")
            .arg("--marker-path")
            .arg(&marker_arg)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn zombie worker"),
    );
    let stdout = zombie.stdout.take().expect("capture zombie stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for zombie claim")
        .expect("read zombie claim");
    assert!(
        line.starts_with("ZOMBIE_CLAIMED:"),
        "expected ZOMBIE_CLAIMED, got: {line}"
    );

    // Expire the lease and let worker B reclaim + ack the job.
    sqlx::query("UPDATE rume_jobs SET lease_expires_at = 0 WHERE id = $1")
        .bind(&job_id)
        .execute(&pool)
        .await
        .expect("expire zombie lease");
    let output = Command::new(&bin)
        .arg("worker")
        .arg("recover-worker")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--worker-id")
        .arg("worker-process-b")
        .output()
        .await
        .expect("run recovery worker");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("JOB_ACKED:{job_id}")),
        "worker B must reclaim and ack: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Release the zombie: its renew/ack must now be fenced by the stale token.
    std::fs::write(marker.path(), b"go").expect("write marker");
    for expected in ["ZOMBIE_RENEW:rejected", "ZOMBIE_ACK:rejected"] {
        line.clear();
        tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {expected}"))
            .expect("read zombie verdict");
        assert_eq!(line.trim(), expected, "zombie verdict mismatch");
    }
    zombie.kill_and_wait().await;
}

#[tokio::test]
async fn test_process_crash_after_side_effect_before_ack() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");

    let queue = PostgresJobQueue::migrate_and_connect(
        &rume::persistence::PostgresBackend::from_pool(pool.clone()),
    )
    .await
    .expect("schema initialized");

    let job_id = queue
        .enqueue(CrashTestJob {
            job_id: "side_effect_before_ack".into(),
            value: 7,
        })
        .await
        .expect("enqueue job");

    let bin = crash_harness_binary();

    // The worker performs the durable side effect and then exits(137) before ack.
    let output = Command::new(&bin)
        .arg("worker")
        .arg("execute-and-crash-before-ack")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--worker-id")
        .arg("worker-process-a")
        .output()
        .await
        .expect("run crashing worker");
    assert_eq!(
        output.status.code(),
        Some(137),
        "worker must crash after the side effect: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("SIDE_EFFECT_EXECUTED:{job_id}")),
        "worker must report the executed side effect"
    );

    // The side effect is durable even though the ack never happened.
    let executed: (i64,) =
        sqlx::query_as("SELECT count(*) FROM crash_test_side_effects WHERE job_id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .expect("query side effects");
    assert_eq!(
        executed.0, 1,
        "side effect must survive the crash exactly once"
    );

    // Expire the crashed worker's lease deterministically.
    sqlx::query("UPDATE rume_jobs SET lease_expires_at = 0 WHERE id = $1")
        .bind(&job_id)
        .execute(&pool)
        .await
        .expect("expire crashed worker lease");

    // A recovery worker reclaims and acknowledges the job without redoing the
    // side effect (the idempotency key is the primary key).
    let output = Command::new(&bin)
        .arg("worker")
        .arg("recover-worker")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--worker-id")
        .arg("worker-process-b")
        .output()
        .await
        .expect("run recovery worker");
    assert!(
        output.status.success(),
        "recovery worker must succeed: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!("JOB_ACKED:{job_id}")),
        "recovery worker must ack the job"
    );

    let status: (String,) = sqlx::query_as("SELECT status FROM rume_jobs WHERE id = $1")
        .bind(&job_id)
        .fetch_one(&pool)
        .await
        .expect("fetch job status");
    assert_eq!(status.0, "completed");

    let executed: (i64,) =
        sqlx::query_as("SELECT count(*) FROM crash_test_side_effects WHERE job_id = $1")
            .bind(&job_id)
            .fetch_one(&pool)
            .await
            .expect("query side effects after recovery");
    assert_eq!(executed.0, 1, "recovery must not repeat the side effect");
}

#[tokio::test]
async fn test_process_crash_after_business_tx_and_outbox_recovery() {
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
        .await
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
    tokio::time::timeout(Duration::from_secs(30), reader_a2.read_line(&mut line))
        .await
        .expect("timed out waiting for child output")
        .expect("read line from child a2");
    assert!(
        line.starts_with("OUTBOX_CLAIMED:"),
        "expected OUTBOX_CLAIMED, got: {line}"
    );

    // Terminate Process A2 abruptly
    child_a2.kill_and_wait().await;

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
        .await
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
    let redis_url = common::containers::redis_base_url().await;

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
    tokio::time::timeout(Duration::from_secs(30), reader_a.read_line(&mut line))
        .await
        .expect("timed out waiting for child output")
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
    child_a.kill_and_wait().await;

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
        .await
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
        .renew(role, "leader-node-a", term_a, Duration::from_millis(600))
        .await
        .expect("renewal query succeeds");
    assert!(
        stale_renewal.is_none(),
        "stale owner Process A must be rejected after Process B took over with term {term_b}"
    );
}

fn marker_count(path: &std::path::Path, needle: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == needle)
        .count()
}

/// RAII marker log: the backing temp directory is deleted when the test ends,
/// even if an assertion panics mid-way.
struct MarkerFile {
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl MarkerFile {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

fn marker_file(label: &str) -> MarkerFile {
    let dir = tempfile::TempDir::new().expect("marker temp dir");
    let path = dir.path().join(format!("rume-crash-{label}.log"));
    MarkerFile { path, _dir: dir }
}

#[tokio::test]
async fn test_process_crash_mid_workflow_step_and_replay_recovery() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let marker = marker_file("workflow");
    let marker_arg = marker.path().to_string_lossy().to_string();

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
        .await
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
        marker_count(marker.path(), "workflow-forward:reserve"),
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
    tokio::time::timeout(Duration::from_secs(30), reader_b.read_line(&mut line))
        .await
        .expect("timed out waiting for child output")
        .expect("read line from workflow child");
    assert!(
        line.starts_with("WORKFLOW_STEP_STARTED:charge:reserved-42"),
        "charge must replay the persisted reserve value, got: {line}"
    );
    child_b.kill_and_wait().await;

    // Crash point proof: reserve was not re-executed, charge did not commit.
    assert_eq!(
        marker_count(marker.path(), "workflow-forward:reserve"),
        1,
        "replay must not re-execute the persisted reserve step"
    );
    assert_eq!(
        marker_count(marker.path(), "workflow-forward:charge-started:reserved-42"),
        1,
        "charge must have started exactly once in the crashed child"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM rume_workflow_runs WHERE id = $1")
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .expect("query workflow run");
    assert_eq!(status, "sleeping", "crashed advance must not commit");
    let journal: Vec<String> = sqlx::query_scalar(
        "SELECT payload FROM rume_workflow_entries WHERE run_id = $1 ORDER BY seq",
    )
    .bind(&run_id)
    .fetch_all(&pool)
    .await
    .expect("query workflow journal");
    let entries = journal.join("\n");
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
        .await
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
        marker_count(marker.path(), "workflow-forward:reserve"),
        1,
        "reserve must still have executed exactly once across the crash"
    );

    let (status, output): (String, Option<Vec<u8>>) =
        sqlx::query_as("SELECT status, output FROM rume_workflow_runs WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("query recovered workflow run");
    assert_eq!(status, "completed");
    let journal: Vec<String> = sqlx::query_scalar(
        "SELECT payload FROM rume_workflow_entries WHERE run_id = $1 ORDER BY seq",
    )
    .bind(&run_id)
    .fetch_all(&pool)
    .await
    .expect("query recovered journal");
    let entries = journal.join("\n");
    assert!(entries.contains("reserve") && entries.contains("charge"));
    let output: String =
        serde_json::from_slice(output.as_deref().expect("completed run has output"))
            .expect("workflow output is JSON");
    assert_eq!(output, "charged:reserved-42");
}

#[tokio::test]
async fn test_process_crash_mid_step_without_artificial_sleep() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let marker = marker_file("workflow-no-sleep");
    let marker_arg = marker.path().to_string_lossy().to_string();

    // One advance runs reserve and starts charge immediately (no sleep), then
    // the child is SIGKILLed while charge holds.
    let mut child = ChildGuard::new(
        Command::new(&bin)
            .arg("workflow")
            .arg("start-no-sleep")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--marker-path")
            .arg(&marker_arg)
            .env("RUME_CRASH_STEP_HOLD_MS", "300000")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn no-sleep workflow"),
    );
    let stdout = child.stdout.take().expect("capture child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for charge")
        .expect("read charge line");
    assert!(
        line.starts_with("WORKFLOW_STEP_STARTED:charge:reserved-42"),
        "charge must start with the reserve value, got: {line}"
    );
    child.kill_and_wait().await;

    // The completed first step is durable even though the crash happened in the
    // very next step of the same advance.
    assert_eq!(
        marker_count(marker.path(), "workflow-forward:reserve"),
        1,
        "reserve must be journaled exactly once"
    );

    let run_id: String =
        sqlx::query_scalar("SELECT id FROM rume_workflow_runs WHERE name = 'crash.subprocess'")
            .fetch_one(&pool)
            .await
            .expect("run id");
    let status: String = sqlx::query_scalar("SELECT status FROM rume_workflow_runs WHERE id = $1")
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .expect("query workflow run");
    // A crashed advance commits nothing; the run stays pending for recovery.
    assert_eq!(status, "pending", "crash mid-step must not commit a status");
    // Per-step entries live in the durable journal, not the run's entries column.
    let journal: Vec<String> = sqlx::query_scalar(
        "SELECT payload FROM rume_workflow_entries WHERE run_id = $1 ORDER BY seq",
    )
    .bind(&run_id)
    .fetch_all(&pool)
    .await
    .expect("query workflow journal");
    let entries = journal.join("\n");
    assert!(entries.contains("reserve"), "{entries}");
    assert!(!entries.contains("charge"), "{entries}");
    // The journal must contain reserve exactly once (no per-step + commit duplication).
    assert_eq!(
        entries.matches("\"name\":\"reserve\"").count(),
        1,
        "reserve entry duplicated in the journal: {entries}"
    );

    sqlx::query("UPDATE rume_workflow_runs SET leased_until = 0 WHERE id = $1")
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("expire workflow lease");

    let output = Command::new(&bin)
        .arg("workflow")
        .arg("advance")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--run-id")
        .arg(&run_id)
        .env("RUME_CRASH_STEP_HOLD_MS", "0")
        .output()
        .await
        .expect("run workflow recovery advance");
    assert!(
        output.status.success(),
        "recovery must succeed: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("WORKFLOW_COMPLETED:charged:reserved-42"),
        "recovery must complete: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        marker_count(marker.path(), "workflow-forward:reserve"),
        1,
        "reserve must never re-run during recovery"
    );
}

#[tokio::test]
async fn test_redis_distributed_lock_crash_recovery() {
    use rume::coordination::{DistributedLock, RedisDistributedLock};

    let redis_url = common::containers::redis_base_url().await;
    let backend = rume::cache::redis::RedisCacheBackend::new(&redis_url).expect("connect redis");
    let prefix = format!("test:crash:lock:{}:", uuid::Uuid::new_v4().simple());
    let resource = "crash-lock";

    let bin = crash_harness_binary();
    let mut child = ChildGuard::new(
        Command::new(&bin)
            .arg("leader")
            .arg("lock-acquire-and-hold")
            .arg("--redis-url")
            .arg(&redis_url)
            .arg("--prefix")
            .arg(&prefix)
            .arg("--resource")
            .arg(resource)
            .arg("--ttl-ms")
            .arg("600")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn lock holder"),
    );
    let stdout = child.stdout.take().expect("capture lock holder stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for lock")
        .expect("read lock line");
    assert!(
        line.starts_with("LOCK_ACQUIRED:"),
        "expected LOCK_ACQUIRED, got: {line}"
    );

    child.kill_and_wait().await;

    // Wait for the TTL to expire, then the surviving node must take the lock.
    let lock = RedisDistributedLock::from_backend(&backend)
        .try_with_prefix(prefix)
        .expect("valid lock prefix");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut acquired = None;
    while tokio::time::Instant::now() < deadline {
        if let Some(guard) = lock
            .acquire(resource, Duration::from_secs(5))
            .await
            .expect("acquire")
        {
            acquired = Some(guard);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let guard = acquired.expect("lock must be recoverable after the holder crashes");
    assert!(lock.release(guard).await.expect("release"));
}

#[tokio::test]
async fn test_process_crash_mid_saga_step_and_resume_recovery() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let saga_id = format!("saga-resume-{}", uuid::Uuid::new_v4());
    let marker = marker_file("saga-resume");
    let marker_arg = marker.path().to_string_lossy().to_string();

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
    tokio::time::timeout(Duration::from_secs(30), reader_a.read_line(&mut line))
        .await
        .expect("timed out waiting for child output")
        .expect("read line from saga child");
    assert!(
        line.starts_with("SAGA_STEP_STARTED:charge"),
        "saga must reach charge before the crash, got: {line}"
    );
    child_a.kill_and_wait().await;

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
    assert_eq!(marker_count(marker.path(), "saga-forward:reserve"), 1);
    assert_eq!(
        marker_count(marker.path(), "saga-forward:charge-started"),
        1
    );
    assert_eq!(marker_count(marker.path(), "saga-compensate:reserve"), 0);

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
        .await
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
    assert_eq!(marker_count(marker.path(), "saga-forward:reserve"), 1);
    assert_eq!(
        marker_count(marker.path(), "saga-forward:charge-started"),
        2
    );
    assert_eq!(marker_count(marker.path(), "saga-compensate:reserve"), 0);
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
}

#[tokio::test]
async fn test_process_crash_mid_saga_step_and_compensation_recovery() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let bin = crash_harness_binary();
    let saga_id = format!("saga-compensate-{}", uuid::Uuid::new_v4());
    let marker = marker_file("saga-compensate");
    let marker_arg = marker.path().to_string_lossy().to_string();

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
    tokio::time::timeout(Duration::from_secs(30), reader_a.read_line(&mut line))
        .await
        .expect("timed out waiting for child output")
        .expect("read line from saga child");
    assert!(
        line.starts_with("SAGA_STEP_STARTED:charge"),
        "saga must reach charge before the crash, got: {line}"
    );
    child_a.kill_and_wait().await;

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
        .await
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
    assert_eq!(marker_count(marker.path(), "saga-forward:reserve"), 1);
    assert_eq!(
        marker_count(marker.path(), "saga-forward:charge-started"),
        1
    );
    assert_eq!(marker_count(marker.path(), "saga-compensate:reserve"), 1);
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
}

#[tokio::test]
async fn test_workflow_pending_run_is_recovered() {
    let (_db, config) = common::containers::create_isolated_postgres_db().await;
    let bin = crash_harness_binary();
    let marker = marker_file("workflow-pending");
    let marker_arg = marker.path().to_string_lossy().to_string();

    // Child dies after creating the run but before enqueueing its AdvanceJob,
    // leaving a Pending run with no wake time.
    let output = Command::new(&bin)
        .arg("workflow")
        .arg("crash-pending")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--marker-path")
        .arg(&marker_arg)
        .output()
        .await
        .expect("run workflow crash-pending");
    assert_eq!(
        output.status.code(),
        Some(137),
        "crash-pending must die abruptly: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let run_id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("WORKFLOW_PENDING:"))
        .unwrap_or_else(|| panic!("expected WORKFLOW_PENDING, got: {stdout}"))
        .to_string();

    // Recovery claims the stranded run, enqueues the advance job, and the
    // workflow worker executes it to completion.
    let output = Command::new(&bin)
        .arg("workflow")
        .arg("recover")
        .arg("--db-url")
        .arg(&config.url)
        .env("RUME_CRASH_STEP_HOLD_MS", "0")
        .output()
        .await
        .expect("run workflow recover");
    assert!(
        output.status.success(),
        "recovery must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("RECOVERY_CLAIMED:1:SCHEDULED:1"),
        "recovery must claim and schedule the stranded run: {stdout}"
    );
    assert!(
        stdout.contains("WORKFLOW_RECOVERED:completed"),
        "the recovered run must reach Completed: {stdout}"
    );
    assert_eq!(marker_count(marker.path(), "workflow-forward:reserve"), 1);
    assert_eq!(
        marker_count(marker.path(), "workflow-forward:charge-started:reserved-42"),
        1
    );

    // The run is terminal and its journal is intact.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let (status, output): (String, Option<Vec<u8>>) =
        sqlx::query_as("SELECT status, output FROM rume_workflow_runs WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("query recovered run");
    assert_eq!(status, "completed");
    let output: String = serde_json::from_slice(output.as_deref().expect("output")).expect("json");
    assert_eq!(output, "charged:reserved-42");
}

#[tokio::test]
async fn test_sqlite_wal_crash_recovery_leaves_no_corruption() {
    use rume::outbox::OutboxRepository;
    use rume::persistence::DatabaseBackend;
    use rume::persistence::SqliteBackend;

    let bin = crash_harness_binary();
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("crash.db");
    let db_arg = db_path.to_string_lossy().to_string();

    // Child opens a WAL write transaction, enlists an outbox row and a business
    // row, then is SIGKILLed while still holding the transaction open.
    let mut child = ChildGuard::new(
        Command::new(&bin)
            .arg("sqlite")
            .arg("wal-hold")
            .arg("--db-path")
            .arg(&db_arg)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn sqlite wal holder"),
    );
    let stdout = child.stdout.take().expect("capture child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for the open transaction")
        .expect("read child line");
    assert_eq!(line.trim(), "SQLITE_TX_OPEN");
    child.kill_and_wait().await;

    // Reopen: the WAL recovers cleanly, the uncommitted transaction is rolled
    // back (no business row, no outbox row), and the database still accepts writes.
    let backend = SqliteBackend::open(&db_arg).await.expect("reopen sqlite");
    let integrity = backend
        .query_scalar("PRAGMA integrity_check")
        .await
        .expect("integrity check")
        .expect("integrity row");
    assert_eq!(integrity, "ok", "reopened WAL must be uncorrupted");
    assert_eq!(
        backend
            .query_scalar("SELECT COUNT(*) FROM crash_wal")
            .await
            .expect("count crash_wal")
            .as_deref(),
        Some("0"),
        "the uncommitted business row must be rolled back"
    );
    assert_eq!(
        backend.pending_count().await.expect("outbox count"),
        0,
        "the uncommitted outbox row must be rolled back"
    );

    backend
        .execute("INSERT INTO crash_wal (id) VALUES ('after-recovery')")
        .await
        .expect("write after recovery");
    assert_eq!(
        backend
            .query_scalar("SELECT COUNT(*) FROM crash_wal")
            .await
            .expect("count after write")
            .as_deref(),
        Some("1")
    );
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn test_mysql_worker_crash_is_reclaimed() {
    use rume::jobs::{Job, JobQueue, MysqlJobQueue};
    use rume::persistence::{DatabaseBackend, MysqlBackend};

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct CrashMysqlJob {
        id: String,
    }

    impl Job for CrashMysqlJob {
        const NAME: &'static str = "crash_mysql_job";
    }

    let (_db, mut config) = common::containers::create_isolated_mysql_db().await;
    config.max_connections = 5;
    let backend = MysqlBackend::new(&config).expect("mysql backend");
    let queue = MysqlJobQueue::from_migrated(backend)
        .await
        .expect("mysql jobs schema");
    let job_id = queue
        .enqueue(CrashMysqlJob {
            id: "mysql-crash-1".into(),
        })
        .await
        .expect("enqueue mysql job");

    let bin = crash_harness_binary();
    let mut child = ChildGuard::new(
        Command::new(&bin)
            .arg("mysql")
            .arg("claim-and-hold")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--worker-id")
            .arg("mysql-worker-a")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn mysql claimer"),
    );
    let stdout = child.stdout.take().expect("capture child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for the mysql claim")
        .expect("read child line");
    assert!(
        line.starts_with("MYSQL_CLAIM_ACQUIRED:"),
        "expected MYSQL_CLAIM_ACQUIRED, got: {line}"
    );
    child.kill_and_wait().await;

    // Expire the crashed worker's lease deterministically.
    queue
        .backend()
        .execute_params(
            "UPDATE rume_jobs SET lease_expires_at = 0 WHERE id = ?",
            &[rume::persistence::DbValue::Text(job_id.clone())],
        )
        .await
        .expect("expire crashed mysql lease");

    let output = Command::new(&bin)
        .arg("mysql")
        .arg("recover-worker")
        .arg("--db-url")
        .arg(&config.url)
        .arg("--worker-id")
        .arg("mysql-worker-b")
        .output()
        .await
        .expect("run mysql recovery worker");
    assert!(
        output.status.success(),
        "mysql recovery must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("MYSQL_JOB_ACKED:{job_id}")),
        "recovery worker must ack the reclaimed job: {stdout}"
    );
    assert_eq!(
        queue.pending_count().await.expect("pending count"),
        0,
        "no job may remain pending after recovery"
    );
}

// SIGTERM is a Unix signal; Windows has no equivalent to deliver to the child.
#[cfg(unix)]
#[tokio::test]
async fn test_http_graceful_sigterm_drains_in_flight_request() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http_get(addr: &str, path: &str) -> (u16, String) {
        // Retry: the child prints the bound address before `run()` starts
        // accepting, so the first connect can race the server.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match tokio::net::TcpStream::connect(addr).await {
                Ok(stream) => break stream,
                Err(err) if tokio::time::Instant::now() < deadline => {
                    let _ = err;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("connect to child server: {err}"),
            }
        };
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("write request");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read response");
        let text = String::from_utf8_lossy(&buf).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status line in response: {text}"));
        (status, text)
    }

    let bin = crash_harness_binary();
    let mut child = ChildGuard::new(
        Command::new(&bin)
            .arg("http")
            .arg("serve-and-wait-sigterm")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn http server"),
    );
    let stdout = child.stdout.take().expect("capture child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for the listener")
        .expect("read listener line");
    let addr = line
        .trim()
        .strip_prefix("HTTP_LISTENING:")
        .unwrap_or_else(|| panic!("expected HTTP_LISTENING, got: {line}"))
        .to_string();

    // Start the slow in-flight request and wait until its handler is running.
    let slow_addr = addr.clone();
    let slow = tokio::spawn(async move { http_get(&slow_addr, "/slow").await });
    let mut started = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut started))
        .await
        .expect("timed out waiting for the slow handler")
        .expect("read handler line");
    assert!(
        started.contains("SLOW_HANDLER_STARTED"),
        "expected SLOW_HANDLER_STARTED, got: {started}"
    );

    // SIGTERM the child (tokio's kill() would be SIGKILL).
    let pid = child.id().expect("child pid");
    let killed = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .await
        .expect("send SIGTERM");
    assert!(killed.success(), "kill -TERM must succeed");

    // Readiness flips to 503 immediately while liveness stays 200.
    let ready_addr = addr.clone();
    assert!(
        common::containers::wait_until(Duration::from_secs(5), move || {
            let addr = ready_addr.clone();
            async move { http_get(&addr, "/health/ready").await.0 == 503 }
        })
        .await,
        "readiness must flip to 503 as soon as shutdown starts"
    );
    assert_eq!(http_get(&addr, "/health/live").await.0, 200);

    // The in-flight request is drained, not aborted.
    let (status, body) = tokio::time::timeout(Duration::from_secs(10), slow)
        .await
        .expect("in-flight request must finish during drain")
        .expect("slow request task");
    assert_eq!(status, 200, "in-flight request must finish 200");
    assert!(body.ends_with("slow-done"), "unexpected body: {body}");

    let exit = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("child must exit after draining")
        .expect("child wait");
    assert!(exit.success(), "graceful SIGTERM shutdown must exit 0");
}

#[tokio::test]
async fn test_batch_callback_survives_crash_after_last_job() {
    use rume::jobs::{BatchBuilder, BatchStore, Job, JobQueue, PostgresJobQueue, SqlBatchStore};
    use rume::persistence::PostgresBackend;

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct BatchWorkJob {
        item: u32,
    }
    impl Job for BatchWorkJob {
        const NAME: &'static str = "crash_batch_work";
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct BatchThenJob;
    impl Job for BatchThenJob {
        const NAME: &'static str = "crash_batch_then";
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct BatchFinallyJob;
    impl Job for BatchFinallyJob {
        const NAME: &'static str = "crash_batch_finally";
    }

    let (_db, config) = common::containers::create_isolated_postgres_db().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await
        .expect("connect to pg");
    let queue = PostgresJobQueue::migrate_and_connect(
        &rume::persistence::PostgresBackend::from_pool(pool.clone()),
    )
    .await
    .expect("jobs schema");
    let store = SqlBatchStore::from_migrated(PostgresBackend::from_pool(pool.clone()))
        .await
        .expect("batch schema");

    let batch = BatchBuilder::new("crash-batch")
        .add_job(BatchWorkJob { item: 1 })
        .then(BatchThenJob)
        .finally(BatchFinallyJob)
        .dispatch(&queue, &store)
        .await
        .expect("dispatch batch");

    // Child records the only job's success (finishing the batch and enqueueing
    // then/finally in the same transaction), then is SIGKILLed before running them.
    let bin = crash_harness_binary();
    let mut child = ChildGuard::new(
        Command::new(&bin)
            .arg("batch")
            .arg("record-and-hold")
            .arg("--db-url")
            .arg(&config.url)
            .arg("--batch-id")
            .arg(&batch.id.0)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn batch recorder"),
    );
    let stdout = child.stdout.take().expect("capture child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for the batch record")
        .expect("read child line");
    assert!(
        line.starts_with("BATCH_RECORDED:"),
        "expected BATCH_RECORDED, got: {line}"
    );
    child.kill_and_wait().await;

    let completed = store
        .load_batch(&batch.id)
        .await
        .expect("load batch")
        .expect("batch exists");
    assert_eq!(completed.status, rume::jobs::BatchStatus::Completed);

    // The crash committed the callbacks with the completion: both are queued
    // and runnable, exactly once each.
    let mut callbacks = Vec::new();
    while let Some(job) = queue.dequeue_for("callback-worker").await.expect("dequeue") {
        callbacks.push(job.name.clone());
        queue
            .ack(&job.id, job.lease_token.as_ref().expect("lease token"))
            .await
            .expect("ack callback");
    }
    callbacks.sort();
    assert_eq!(callbacks, vec!["crash_batch_finally", "crash_batch_then"]);
    assert_eq!(queue.pending_count().await.expect("pending"), 0);
}
