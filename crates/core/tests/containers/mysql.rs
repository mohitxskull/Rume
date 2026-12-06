#![cfg(feature = "mysql")]

use std::sync::Arc;

use testcontainers_modules::mysql::Mysql;

use rume::outbox::{OutboxMessage, OutboxRepository, OutboxStatus, TransactionalOutbox};
use rume::persistence::{
    DatabaseBackend, DatabaseConfig, DatabasePool, DatabaseTransaction, Migration, Migrator,
    MysqlBackend,
};

use crate::common;

// Why: Tests in this module share one MySQL server container (`shared_mysql()`), and
// `GET_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'), 60)` is server-global across databases; serializing tests
// that acquire or inspect `rume_migrations_lock` prevents parallel test runs from racing on
// `IS_FREE_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'))` (revisit if tests use per-test containers or
// schema-scoped lock names).
static MYSQL_MIGRATION_TEST_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn start_mysql_node() -> (
    &'static testcontainers_modules::testcontainers::ContainerAsync<Mysql>,
    MysqlBackend,
    DatabaseConfig,
) {
    let node = common::containers::shared_mysql().await;
    let (_db_name, mut config) = common::containers::create_isolated_mysql_db().await;
    config.max_connections = 5;
    let backend = MysqlBackend::new(&config).expect("create mysql backend");

    // Initialize outbox schema
    backend
        .execute(MysqlBackend::OUTBOX_TABLE_SCHEMA)
        .await
        .expect("init outbox schema");

    (node, backend, config)
}

#[tokio::test]
async fn test_mysql_unified_database_conformance_suite() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, config) = start_mysql_node().await;
    let pool = DatabasePool::new(backend, config.with_max_connections(16));
    rume::testing::verify_database_conformance(&pool, rume::persistence::SqlDialect::MySql)
        .await
        .expect("mysql database conformance suite must pass");
    pool.close_async().await;
}

#[tokio::test]
async fn test_mysql_pool_lifecycle_and_ping() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, config) = start_mysql_node().await;

    backend.ping().await.expect("ping successful");

    let pool = DatabasePool::new(backend.clone(), config);
    let _lease = pool.acquire_lease().expect("acquire lease");
    assert_eq!(pool.status().leased_connections, 1);
}

#[tokio::test]
async fn test_mysql_execute_and_query_scalar() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    backend
        .execute(
            "CREATE TABLE users (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(255) NOT NULL)",
        )
        .await
        .expect("create table");

    let affected = backend
        .execute("INSERT INTO users (name) VALUES ('Alice'), ('Bob')")
        .await
        .expect("insert rows");
    assert_eq!(affected, 2);

    let count = backend
        .query_scalar("SELECT count(*) FROM users")
        .await
        .expect("query scalar")
        .expect("some count");
    assert_eq!(count, "2");

    let first_name = backend
        .query_scalar("SELECT name FROM users WHERE id = 1")
        .await
        .expect("query scalar")
        .expect("some name");
    assert_eq!(first_name, "Alice");
}

#[tokio::test]
async fn test_mysql_transaction_commit_and_rollback() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    backend
        .execute("CREATE TABLE accounts (id VARCHAR(32) PRIMARY KEY, balance INT NOT NULL)")
        .await
        .expect("create accounts");

    // 1. Commit scenario
    let tx1 = backend.begin_transaction().await.expect("begin tx1");
    tx1.execute("INSERT INTO accounts (id, balance) VALUES ('acc_1', 100)")
        .await
        .expect("insert in tx1");
    tx1.commit().await.expect("commit tx1");

    let balance = backend
        .query_scalar("SELECT balance FROM accounts WHERE id = 'acc_1'")
        .await
        .expect("query balance")
        .expect("some balance");
    assert_eq!(balance, "100");

    // An unsupported scalar type must surface a decode error, not look NULL.
    let decimal = backend
        .query_scalar("SELECT CAST(1.5 AS DECIMAL(10,2))")
        .await;
    assert!(
        matches!(
            decimal,
            Err(rume::persistence::PersistenceError::DecodeError { .. })
        ),
        "direct DECIMAL decode must not masquerade as NULL, got: {decimal:?}"
    );
    // A real SQL NULL still maps to `Ok(None)`.
    assert_eq!(
        backend
            .query_scalar("SELECT NULL")
            .await
            .expect("null scalar"),
        None
    );

    // 2. Rollback scenario
    let tx2 = backend.begin_transaction().await.expect("begin tx2");
    tx2.execute("INSERT INTO accounts (id, balance) VALUES ('acc_2', 200)")
        .await
        .expect("insert in tx2");
    tx2.rollback().await.expect("rollback tx2");

    let acc2 = backend
        .query_scalar("SELECT count(*) FROM accounts WHERE id = 'acc_2'")
        .await
        .expect("query acc2")
        .expect("count");
    assert_eq!(acc2, "0");
}

#[tokio::test]
async fn test_mysql_transaction_drop_auto_rollback() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    backend
        .execute("CREATE TABLE audit_log (msg VARCHAR(255) NOT NULL)")
        .await
        .expect("create audit_log");

    {
        let tx = backend.begin_transaction().await.expect("begin tx");
        tx.execute("INSERT INTO audit_log (msg) VALUES ('should be dropped')")
            .await
            .expect("insert in tx");
        // tx dropped here without commit
    }

    // Allow background async rollback to process
    tokio::task::yield_now().await;

    let count = backend
        .query_scalar("SELECT count(*) FROM audit_log")
        .await
        .expect("query count")
        .expect("count");
    assert_eq!(count, "0");
}

#[tokio::test]
async fn test_mysql_transactional_outbox_atomicity() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    backend
        .execute("CREATE TABLE orders (id VARCHAR(64) PRIMARY KEY, status VARCHAR(32) NOT NULL)")
        .await
        .expect("create orders");

    // 1. Successful business mutation + outbox save in same transaction
    let tx = backend.begin_transaction().await.expect("begin tx");
    tx.execute("INSERT INTO orders (id, status) VALUES ('order_1', 'placed')")
        .await
        .expect("insert order");

    let msg1 = OutboxMessage::new(
        "msg_1".to_string(),
        "OrderPlaced".to_string(),
        b"{\"order_id\":\"order_1\"}".to_vec(),
    );
    backend.save_tx(&tx, msg1).await.expect("save outbox in tx");
    tx.commit().await.expect("commit tx");

    assert_eq!(backend.pending_count().await.expect("pending count"), 1);

    // 2. Failed business transaction rolls back outbox message as well
    let tx_fail = backend.begin_transaction().await.expect("begin tx fail");
    tx_fail
        .execute("INSERT INTO orders (id, status) VALUES ('order_2', 'placed')")
        .await
        .expect("insert order 2");

    let msg2 = OutboxMessage::new(
        "msg_2".to_string(),
        "OrderPlaced".to_string(),
        b"{\"order_id\":\"order_2\"}".to_vec(),
    );
    backend
        .save_tx(&tx_fail, msg2)
        .await
        .expect("save outbox 2 in tx");
    tx_fail.rollback().await.expect("rollback tx fail");

    assert_eq!(backend.pending_count().await.expect("pending count"), 1);
}

#[tokio::test]
async fn test_mysql_outbox_claims_skip_locked_and_lease() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    let backend = Arc::new(backend);

    let base_time = rume::now().timestamp().max(0) as u64;
    for i in 1..=10 {
        let mut msg = OutboxMessage::new(
            format!("msg_{i}"),
            "InventoryReserved".to_string(),
            format!("{{\"item\":{i}}}").into_bytes(),
        );
        msg.created_at = base_time + (i as u64 * 10);
        backend.save(msg).await.expect("save outbox message");
    }

    assert_eq!(backend.pending_count().await.expect("pending count"), 10);

    // Concurrent claims with SKIP LOCKED
    let b1 = Arc::clone(&backend);
    let b2 = Arc::clone(&backend);

    let handle1 = tokio::spawn(async move { b1.claim_pending_with_lease(5, 60).await.unwrap() });
    let handle2 = tokio::spawn(async move { b2.claim_pending_with_lease(5, 60).await.unwrap() });

    let (c1, c2) = tokio::join!(handle1, handle2);
    let c1 = c1.unwrap();
    let c2 = c2.unwrap();

    assert_eq!(c1.len(), 5);
    assert_eq!(c2.len(), 5);

    // Ensure completely disjoint claims (no duplicate processing)
    for m1 in &c1 {
        for m2 in &c2 {
            assert_ne!(m1.id, m2.id, "claims must be mutually exclusive");
        }
    }

    // Mark c1 published with lease tokens
    for m in &c1 {
        let token = m.lease_token.as_ref().unwrap();
        backend
            .mark_published(&m.id, token)
            .await
            .expect("mark published");
    }

    assert_eq!(backend.published_count().await.expect("published count"), 5);
}

#[tokio::test]
async fn test_mysql_outbox_expired_claim_recovery() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    let msg = OutboxMessage::new(
        "msg_timeout".to_string(),
        "PaymentProcessed".to_string(),
        b"{\"amount\":100}".to_vec(),
    );
    backend.save(msg).await.expect("save message");

    // Claim with 1 second lease
    let claimed = backend
        .claim_pending_with_lease(1, 1)
        .await
        .expect("claim message");
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].status, OutboxStatus::InFlight);

    // Expire lease deterministically in storage
    backend
        .execute("UPDATE rume_outbox SET lease_expires_at = 0 WHERE status = 'inflight'")
        .await
        .expect("expire lease");

    let recovered = backend
        .recover_expired_claims(1)
        .await
        .expect("recover claims");
    assert_eq!(recovered, 1);

    // Can be claimed again
    let reclaimed = backend
        .claim_pending_with_lease(1, 60)
        .await
        .expect("reclaim message");
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].id, "msg_timeout");
}

#[tokio::test]
async fn test_mysql_outbox_lease_expiry_rejects_completion_before_another_claims() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;
    backend
        .init_outbox_table()
        .await
        .expect("init outbox table failed");

    let msg = OutboxMessage::new("msg_mysql_exp", "order.created", b"{}".to_vec());
    backend.save(msg).await.expect("save outbox message");

    // Claim with lease_duration_secs = 0 -> immediately expired against UNIX_TIMESTAMP()
    let claimed = backend
        .claim_pending_with_lease(1, 0)
        .await
        .expect("claim message");
    assert_eq!(claimed.len(), 1);
    let token = claimed[0].lease_token.as_ref().unwrap();

    // Worker attempts mark_published after lease expired -> must be rejected
    let res = backend.mark_published("msg_mysql_exp", token).await;
    assert!(
        res.is_err(),
        "mark_published must fail when lease has expired in MySQL"
    );

    // Worker attempts mark_failed after lease expired -> must be rejected
    let fail_res = backend
        .mark_failed_with_max_retries("msg_mysql_exp", token, "transient db failure".into(), 5)
        .await;
    assert!(
        fail_res.is_err(),
        "mark_failed must fail when lease has expired in MySQL"
    );

    assert_eq!(backend.published_count().await.unwrap(), 0);
}

#[tokio::test]
async fn test_mysql_parameterized_transaction_and_native_escape_hatch() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;

    backend
        .execute("CREATE TABLE test_mysql_params (id VARCHAR(64) PRIMARY KEY, title VARCHAR(255) NOT NULL, amount BIGINT, note TEXT);")
        .await
        .expect("create table");

    let tx = backend.begin_transaction().await.expect("begin tx");

    let injection_str = "'; DROP TABLE test_mysql_params; --";
    let unicode_note = "Safe 🚀 MySQL UTF-8: 'quotes' and \\backslashes\\";

    let rows = tx
        .execute_params(
            "INSERT INTO test_mysql_params (id, title, amount, note) VALUES (?, ?, ?, ?)",
            &rume::params!["row-1", injection_str, 54321_i64, unicode_note,],
        )
        .await
        .expect("execute_params should succeed");
    assert_eq!(rows, 1);

    // Insert with null amount and note
    let rows_null = tx
        .execute_params(
            "INSERT INTO test_mysql_params (id, title, amount, note) VALUES (?, ?, ?, ?)",
            &rume::params![
                "row-2",
                "Second MySQL Row",
                None as Option<i64>,
                None as Option<String>,
            ],
        )
        .await
        .expect("insert null values");
    assert_eq!(rows_null, 1);

    // Query scalar params inside transaction
    let retrieved = tx
        .query_scalar_params(
            "SELECT title FROM test_mysql_params WHERE id = ?",
            &rume::params!["row-1"],
        )
        .await
        .expect("query scalar")
        .expect("found title");
    assert_eq!(retrieved, injection_str);

    tx.commit().await.expect("commit tx");

    // Test raw_tx native escape hatch
    let tx_native = backend.begin_transaction().await.expect("begin native tx");
    let mut guard = tx_native.raw_tx().lock().await;
    let active_tx = guard.as_mut().expect("active tx present");
    sqlx::query("INSERT INTO test_mysql_params (id, title, amount, note) VALUES (?, ?, ?, ?)")
        .bind("row-native")
        .bind("Native Driver Row")
        .bind(8888_i64)
        .bind("Direct SQLx Access")
        .execute(&mut **active_tx)
        .await
        .expect("native SQLx execute");
    drop(guard);
    tx_native.commit().await.expect("commit native tx");

    let count = backend
        .query_scalar("SELECT count(*) FROM test_mysql_params")
        .await
        .expect("count")
        .expect("count present");
    assert_eq!(count, "3");
}

#[tokio::test]
async fn test_mysql_migration_lock_ordering_and_durability() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, config) = start_mysql_node().await;

    let migrator = Migrator::new().add_migration(
        Migration::from_sql(
            "20261108_01_init",
            "create users table",
            "CREATE TABLE test_users (id INT PRIMARY KEY, name VARCHAR(50));",
        )
        .with_down("DROP TABLE test_users;"),
    );

    // 1. Run pending migrations: must acquire named lock, commit transaction, and release named lock
    let summary = migrator
        .run_pending_backend(&backend)
        .await
        .expect("run_pending_backend should succeed");
    assert_eq!(summary.applied, vec!["20261108_01_init".to_string()]);

    // 2. Ledger must be durably committed
    let count = backend
        .query_scalar("SELECT count(*) FROM rume_migrations WHERE id = '20261108_01_init'")
        .await
        .expect("query ledger")
        .expect("count present");
    assert_eq!(count, "1", "migration row must be durably committed");

    // 3. Named lock must be released so an independent session can acquire it immediately.
    // Use an independent MysqlBackend pool so MySQL's same-session recursive GET_LOCK cannot mask a leaked lock.
    let probe_backend = MysqlBackend::new(&config).expect("independent mysql probe backend");
    let is_free = probe_backend
        .query_scalar("SELECT IS_FREE_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'))")
        .await
        .expect("check IS_FREE_LOCK")
        .expect("IS_FREE_LOCK present");
    assert_eq!(
        is_free, "1",
        "named lock must be completely free after run_pending"
    );
    let tx_lock = probe_backend
        .begin_transaction()
        .await
        .expect("begin tx on independent session to probe lock");
    let lock_res = tx_lock
        .query_scalar("SELECT GET_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'), 0)")
        .await
        .expect("acquire named lock")
        .expect("lock result present");
    assert_eq!(
        lock_res, "1",
        "independent session must be able to acquire named lock after run_pending"
    );
    tx_lock
        .execute("SELECT RELEASE_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'))")
        .await
        .expect("release lock");
    tx_lock.commit().await.expect("commit probe tx");

    // 4. Rollback last migration
    let rolled_back = migrator
        .rollback_last_backend(&backend)
        .await
        .expect("rollback should succeed");
    assert_eq!(rolled_back, Some("20261108_01_init".to_string()));

    // 5. Ledger row must be removed
    let count_after = backend
        .query_scalar("SELECT count(*) FROM rume_migrations WHERE id = '20261108_01_init'")
        .await
        .expect("query ledger")
        .expect("count present");
    assert_eq!(
        count_after, "0",
        "migration row must be deleted on rollback"
    );

    // 6. Named lock must be released after rollback (verified from independent session)
    let is_free2 = probe_backend
        .query_scalar("SELECT IS_FREE_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'))")
        .await
        .expect("check IS_FREE_LOCK")
        .expect("IS_FREE_LOCK present");
    assert_eq!(
        is_free2, "1",
        "named lock must be completely free after rollback_last"
    );
    let tx_lock2 = probe_backend
        .begin_transaction()
        .await
        .expect("begin tx on independent session to probe lock");
    let lock_res2 = tx_lock2
        .query_scalar("SELECT GET_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'), 0)")
        .await
        .expect("acquire named lock")
        .expect("lock result present");
    assert_eq!(
        lock_res2, "1",
        "independent session must be able to acquire named lock after rollback_last"
    );
    tx_lock2
        .execute("SELECT RELEASE_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'))")
        .await
        .expect("release lock");
    tx_lock2.commit().await.expect("commit probe tx");
}

#[tokio::test]
async fn mysql_per_migration_records_prior_migration_when_later_migration_fails() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, config) = start_mysql_node().await;

    let migrator = Migrator::new()
        .add_migration(
            Migration::from_sql(
                "20261108_01_valid_table",
                "create valid table",
                "CREATE TABLE valid_mig_table (id INT PRIMARY KEY);",
            )
            .with_down("DROP TABLE valid_mig_table;"),
        )
        .add_migration(Migration::from_sql(
            "20261108_02_failing_migration",
            "fails mid-way",
            "CREATE TABLE partial_mig_table (id INT PRIMARY KEY); SELECT * FROM non_existent_table_boom;",
        ));

    let err = migrator
        .run_pending_backend(&backend)
        .await
        .expect_err("second migration must fail");
    assert!(
        matches!(
            err,
            rume::persistence::PersistenceError::MigrationError { ref migration, .. }
            if migration == "20261108_02_failing_migration"
        ),
        "expected MigrationError for second migration, got: {err:?}"
    );

    // #1 table exists AND #1 remains recorded in rume_migrations (no false outer rollback drift).
    let mig1_count = backend
        .query_scalar("SELECT count(*) FROM rume_migrations WHERE id = '20261108_01_valid_table'")
        .await
        .expect("query migration #1 ledger row")
        .expect("count present");
    assert_eq!(mig1_count, "1", "#1 must stay recorded in rume_migrations");

    let table1_rows = backend
        .query_scalar("SELECT count(*) FROM valid_mig_table")
        .await
        .expect("valid_mig_table must exist")
        .expect("count present");
    assert_eq!(table1_rows, "0");

    // #2 must NOT be recorded in rume_migrations.
    let mig2_count = backend
        .query_scalar(
            "SELECT count(*) FROM rume_migrations WHERE id = '20261108_02_failing_migration'",
        )
        .await
        .expect("query migration #2 ledger row")
        .expect("count present");
    assert_eq!(
        mig2_count, "0",
        "#2 must not be recorded in rume_migrations"
    );

    // Lock must be released synchronously before returning the error, verified from an independent session.
    let probe_backend = MysqlBackend::new(&config).expect("independent mysql probe backend");
    let is_free = probe_backend
        .query_scalar("SELECT IS_FREE_LOCK(CONCAT(DATABASE(), ':rume_migrations_lock'))")
        .await
        .expect("check IS_FREE_LOCK")
        .expect("IS_FREE_LOCK present");
    assert_eq!(
        is_free, "1",
        "rume_migrations_lock must be released after migration failure"
    );
}

#[tokio::test]
async fn test_mysql_transaction_raw_no_param_and_error_classification() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    use rume::persistence::PersistenceError;

    let (_node, backend, _config) = start_mysql_node().await;

    // 1. Implicit-commit DDL must be rejected inside a managed MySQL transaction (#20),
    // while non-transactional DDL on the backend and raw no-param DML inside the transaction succeed.
    backend
        .execute("CREATE TABLE mysql_raw_a (id INT PRIMARY KEY)")
        .await
        .expect("backend.execute raw DDL must succeed");

    let tx = backend.begin_transaction().await.expect("begin tx");
    let ddl_err = tx
        .execute("CREATE TABLE mysql_raw_forbidden (id INT PRIMARY KEY)")
        .await
        .expect_err("implicit-commit DDL inside MysqlTransaction must fail closed");
    assert!(
        matches!(ddl_err, PersistenceError::TransactionError(_)),
        "expected TransactionError for implicit-commit DDL, got {ddl_err:?}"
    );
    tx.execute_params("INSERT INTO mysql_raw_a (id) VALUES (1)", &[])
        .await
        .expect("tx.execute_params with empty params must succeed");

    let count_a = tx
        .query_scalar("SELECT count(*) FROM mysql_raw_a")
        .await
        .expect("query mysql_raw_a")
        .expect("count present");
    assert_eq!(count_a, "1");
    tx.commit().await.expect("commit raw DML tx");

    // 2. Killing the transaction's MySQL connection causes subsequent transaction calls to hit
    // an IO/EOF error, which must classify via `map_sqlx_error` as `ConnectionFailed` (not `QueryFailed`).
    let tx_drop = backend.begin_transaction().await.expect("begin tx_drop");
    let conn_id = tx_drop
        .query_scalar("SELECT CONNECTION_ID()")
        .await
        .expect("read CONNECTION_ID()")
        .expect("conn id present");
    let conn_num: u64 = conn_id.parse().expect("numeric connection id");

    backend
        .execute(&format!("KILL {conn_num}"))
        .await
        .expect("kill connection");

    let err_exec = tx_drop
        .execute("SELECT 1")
        .await
        .expect_err("execute on killed tx must fail");
    assert!(
        matches!(err_exec, PersistenceError::ConnectionFailed(_)),
        "expected ConnectionFailed from map_sqlx_error on killed tx execute, got: {err_exec:?}"
    );

    let err_exec_params = tx_drop
        .execute_params("SELECT ?", &rume::params![1_i64])
        .await
        .expect_err("execute_params on killed tx must fail");
    assert!(
        matches!(err_exec_params, PersistenceError::ConnectionFailed(_)),
        "expected ConnectionFailed from map_sqlx_error on killed tx execute_params, got: {err_exec_params:?}"
    );

    let err_qs = tx_drop
        .query_scalar("SELECT 1")
        .await
        .expect_err("query_scalar on killed tx must fail");
    assert!(
        matches!(err_qs, PersistenceError::ConnectionFailed(_)),
        "expected ConnectionFailed from map_sqlx_error on killed tx query_scalar, got: {err_qs:?}"
    );

    let err_fa = tx_drop
        .fetch_all("SELECT 1", &[])
        .await
        .expect_err("fetch_all on killed tx must fail");
    assert!(
        matches!(err_fa, PersistenceError::ConnectionFailed(_)),
        "expected ConnectionFailed from map_sqlx_error on killed tx fetch_all, got: {err_fa:?}"
    );

    let err_fo = tx_drop
        .fetch_optional("SELECT 1", &[])
        .await
        .expect_err("fetch_optional on killed tx must fail");
    assert!(
        matches!(err_fo, PersistenceError::ConnectionFailed(_)),
        "expected ConnectionFailed from map_sqlx_error on killed tx fetch_optional, got: {err_fo:?}"
    );
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct MysqlInvoiceJob {
    invoice_id: String,
}

impl rume::jobs::Job for MysqlInvoiceJob {
    const NAME: &'static str = "mysql_send_invoice";
}

#[tokio::test]
async fn test_mysql_job_queue_enqueue_dequeue_ack_defer_and_retry() {
    use std::time::Duration;

    use rume::jobs::{JobQueue, MysqlJobQueue};

    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, config) = start_mysql_node().await;
    backend
        .execute(MysqlJobQueue::SCHEMA)
        .await
        .expect("jobs schema");
    let pool = DatabasePool::new(backend, config.with_max_connections(4));
    let queue = MysqlJobQueue::from_backend(pool.backend());

    let job_id = queue
        .enqueue(MysqlInvoiceJob {
            invoice_id: "inv-1".into(),
        })
        .await
        .expect("enqueue");
    assert_eq!(queue.pending_count().await.unwrap(), 1);

    let job = queue
        .dequeue_for("worker-a")
        .await
        .expect("dequeue")
        .expect("job");
    assert_eq!(job.id, job_id);
    assert_eq!(job.name, "mysql_send_invoice");
    assert_eq!(job.attempt, 1);
    assert_eq!(job.assigned_worker.as_deref(), Some("worker-a"));
    let token = job.lease_token.clone().expect("lease token");
    assert_eq!(queue.pending_count().await.unwrap(), 0);

    // A stale lease token cannot ack or defer.
    assert!(queue.ack(&job_id, "bogus-token").await.is_err());

    // Defer re-queues without consuming a retry attempt.
    queue
        .defer(job.clone(), &token, Duration::ZERO)
        .await
        .expect("defer");
    assert_eq!(queue.pending_count().await.unwrap(), 1);

    let job = queue
        .dequeue_for("worker-b")
        .await
        .expect("dequeue")
        .expect("job");
    assert_eq!(job.attempt, 1, "defer must roll the attempt back");
    let token = job.lease_token.clone().expect("lease token");

    // Nack consumes an attempt and schedules a retry.
    queue.nack(job, &token, Duration::ZERO).await.expect("nack");
    assert_eq!(queue.pending_count().await.unwrap(), 1);

    let job = queue
        .dequeue_for("worker-c")
        .await
        .expect("dequeue")
        .expect("job");
    assert_eq!(job.attempt, 2, "nack must consume one attempt");
    let token = job.lease_token.expect("lease token");
    queue.ack(&job_id, &token).await.expect("ack");
    assert_eq!(queue.pending_count().await.unwrap(), 0);
}

#[tokio::test]
async fn test_mysql_null_bind_into_non_text_columns() {
    use rume::persistence::DbValue;

    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;
    backend
        .execute(
            "CREATE TABLE IF NOT EXISTS null_bind_test (
                id VARCHAR(64) PRIMARY KEY,
                counter BIGINT,
                flag BOOLEAN,
                ratio DOUBLE,
                raw BLOB
            )",
        )
        .await
        .expect("create table");

    // The first prepared execution on a fresh connection binds DbValue::Null
    // directly to non-TEXT columns (BIGINT, BOOLEAN, DOUBLE, BLOB).
    backend
        .execute_params(
            "INSERT INTO null_bind_test (id, counter, flag, ratio, raw) VALUES (?, ?, ?, ?, ?)",
            &[
                DbValue::Text("row-1".to_string()),
                DbValue::Null,
                DbValue::Null,
                DbValue::Null,
                DbValue::Null,
            ],
        )
        .await
        .expect("inserting DbValue::Null into non-TEXT columns must succeed");

    let row = backend
        .fetch_optional(
            "SELECT counter, flag, ratio, raw FROM null_bind_test WHERE id = ?",
            &[DbValue::Text("row-1".to_string())],
        )
        .await
        .expect("select row")
        .expect("row-1 must exist");
    assert_eq!(row.get_value("counter").unwrap(), &DbValue::Null);
    assert_eq!(row.get_value("flag").unwrap(), &DbValue::Null);
    assert_eq!(row.get_value("ratio").unwrap(), &DbValue::Null);
    assert_eq!(row.get_value("raw").unwrap(), &DbValue::Null);
}

#[cfg(feature = "workflow")]
#[tokio::test]
async fn test_mysql_workflow_store_round_trip_and_tenant_isolation() {
    use rume::workflow::{Commit, Entry, NewRun, RunId, RunStatus, SqlWorkflowStore, Store};

    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;
    let store = SqlWorkflowStore::from_migrated(Arc::new(backend))
        .await
        .expect("workflow schema");
    let at = |secs: i64| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0).unwrap();

    let id = RunId::from("my-run-1");
    store
        .create(NewRun {
            id: id.clone(),
            name: "mysql-flow".to_string(),
            input: b"7".to_vec(),
            created_at: at(1_000),
        })
        .await
        .expect("create");

    let record = store.load(&id).await.expect("load").expect("exists");
    assert_eq!(record.status, RunStatus::Pending);
    assert!(record.entries.is_empty());

    store
        .commit(
            &id,
            Commit {
                entries: vec![Entry::sleep(1, at(2_000))],
                status: RunStatus::Sleeping,
                wake_at: Some(at(2_000)),
                output: None,
                error: None,
                lease_token: None,
                updated_at: at(1_100),
            },
        )
        .await
        .expect("commit");

    let record = store.load(&id).await.expect("load").expect("exists");
    assert_eq!(record.status, RunStatus::Sleeping);
    assert_eq!(record.wake_at, Some(at(2_000)));
    assert_eq!(record.entries.len(), 1);
    assert_eq!(record.updated_at, at(1_100));

    let tenant_id = RunId::from("my-run-tenant");
    store
        .create_for_tenant(
            NewRun {
                id: tenant_id.clone(),
                name: "tenant-flow".to_string(),
                input: b"1".to_vec(),
                created_at: at(1_000),
            },
            "tenant-a",
        )
        .await
        .expect("create tenant run");
    assert!(
        store.load(&tenant_id).await.expect("load").is_none(),
        "unscoped load must not see a tenant run"
    );
    assert!(
        store
            .load_for_tenant(&tenant_id, "tenant-b")
            .await
            .expect("load")
            .is_none(),
        "another tenant must not see the run"
    );
    assert!(
        store
            .load_for_tenant(&tenant_id, "tenant-a")
            .await
            .expect("load")
            .is_some(),
        "the owning tenant must see the run"
    );
}

#[tokio::test]
async fn test_mysql_security_sql_stores_conformance() {
    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;
    crate::common::security_stores::run_security_store_conformance(Arc::new(backend)).await;
}

#[tokio::test]
async fn test_mysql_webhook_delivery_store_lifecycle_lease_expiry_and_endpoint_isolation() {
    use std::time::Duration;

    use rume::webhooks::{
        SqlWebhookDeliveryStore, WebhookDeliveryRecord, WebhookDeliveryStatus, WebhookDeliveryStore,
    };

    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;
    let store = SqlWebhookDeliveryStore::from_migrated(Arc::new(backend.clone()))
        .await
        .expect("webhook schema");

    let at = |secs: i64| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0).unwrap();
    // Why: MySQL stores `payload` as JSON and canonicalizes it on read, so keep the
    // payload canonical to make record round-trips comparable field-for-field.
    let record = |id: &str, endpoint: &str, next: i64, created: i64| WebhookDeliveryRecord {
        id: id.to_string(),
        endpoint_id: endpoint.to_string(),
        event_type: "invoice.paid".to_string(),
        payload: "{}".to_string(),
        status: WebhookDeliveryStatus::Pending,
        attempt: 0,
        next_attempt_at: Some(at(next)),
        last_response: None,
        created_at: at(created),
        updated_at: at(created),
    };

    let wh1 = record("wh-1", "ep-a", 900, 1_000);
    let wh2 = record("wh-2", "ep-a", 950, 1_001);
    let future = record("wh-future", "ep-a", 5_000, 1_002);
    let wh_b = record("wh-b", "ep-b", 900, 1_003);
    for item in [wh1.clone(), wh2.clone(), future.clone(), wh_b.clone()] {
        store.upsert(item).await.expect("seed delivery");
    }

    // Get round-trips every persisted field.
    assert_eq!(
        store.get("wh-1").await.expect("get wh-1"),
        Some(wh1.clone())
    );
    assert_eq!(store.get("missing").await.expect("get missing"), None);

    // Endpoint-scoped listing never leaks across endpoints.
    let ep_a: Vec<String> = store
        .list_by_endpoint("ep-a")
        .await
        .expect("list ep-a")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ep_a, vec!["wh-1", "wh-2", "wh-future"]);
    let ep_b: Vec<String> = store
        .list_by_endpoint("ep-b")
        .await
        .expect("list ep-b")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ep_b, vec!["wh-b"]);

    // Only pending records due at or before `now` are listed.
    let due: Vec<String> = store
        .list_due(at(1_000), 10)
        .await
        .expect("list due")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(due, vec!["wh-1", "wh-2", "wh-b"]);

    // Claim leases the two oldest due records and moves them InFlight.
    let claimed = store
        .claim_due(at(1_000), 2, Duration::from_secs(30))
        .await
        .expect("claim due");
    assert_eq!(claimed.len(), 2);
    assert_eq!(claimed[0].id, "wh-1");
    assert_eq!(claimed[1].id, "wh-2");
    for item in &claimed {
        assert_eq!(item.status, WebhookDeliveryStatus::InFlight);
        assert_eq!(item.next_attempt_at, Some(at(1_030)));
    }

    // A live claim is no longer listed as due.
    let due_after_claim: Vec<String> = store
        .list_due(at(1_000), 10)
        .await
        .expect("list due after claim")
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(due_after_claim, vec!["wh-b"]);

    // Completing with the matching lease succeeds exactly once.
    let mut done = claimed[1].clone();
    let lease = done.next_attempt_at;
    done.status = WebhookDeliveryStatus::Delivered;
    done.attempt = 1;
    done.next_attempt_at = None;
    done.last_response = Some("HTTP 200".into());
    done.updated_at = at(1_005);
    assert!(
        store
            .complete_delivery(done.clone(), lease)
            .await
            .expect("complete delivered"),
        "matching lease must finalize the record"
    );
    assert!(
        !store
            .complete_delivery(done, lease)
            .await
            .expect("complete delivered again"),
        "a finalized record is no longer InFlight"
    );

    // Expire wh-1's lease directly in storage, then reclaim it at a later `now`.
    backend
        .execute(
            "UPDATE rume_webhook_deliveries \
             SET next_attempt_at = CAST('1970-01-01 00:08:20.000000' AS DATETIME(6)) \
             WHERE id = 'wh-1'",
        )
        .await
        .expect("expire wh-1 lease");

    let reclaimed = store
        .claim_due(at(1_100), 1, Duration::from_secs(30))
        .await
        .expect("reclaim expired lease");
    assert_eq!(reclaimed.len(), 1);
    let mut reclaimed = reclaimed.into_iter().next().unwrap();
    assert_eq!(reclaimed.id, "wh-1");
    let fresh_lease = reclaimed.next_attempt_at;
    assert_eq!(fresh_lease, Some(at(1_130)));

    // The stale worker's old lease can no longer overwrite the reclaimed claim.
    let mut stale = reclaimed.clone();
    stale.status = WebhookDeliveryStatus::Pending;
    stale.attempt = 1;
    stale.next_attempt_at = Some(at(1_330));
    stale.last_response = Some("HTTP 500".into());
    assert!(
        !store
            .complete_delivery(stale, Some(at(1_030)))
            .await
            .expect("stale complete"),
        "a superseded lease must not overwrite the active claim"
    );

    reclaimed.status = WebhookDeliveryStatus::Delivered;
    reclaimed.attempt = 1;
    reclaimed.next_attempt_at = None;
    reclaimed.last_response = Some("HTTP 200".into());
    reclaimed.updated_at = at(1_105);
    assert!(
        store
            .complete_delivery(reclaimed, fresh_lease)
            .await
            .expect("complete reclaimed"),
        "the active lease must finalize the reclaimed record"
    );
    assert_eq!(
        store
            .get("wh-1")
            .await
            .expect("get wh-1 final")
            .expect("wh-1 exists")
            .status,
        WebhookDeliveryStatus::Delivered
    );
}

#[tokio::test]
async fn test_mysql_sql_presence_round_trip_heartbeat_expiry_and_tenant_isolation() {
    use std::time::Duration;

    use rume_foundation::time::{TestClock, scope};
    use rume_realtime::broadcast::{
        Member, PresenceError, PresenceStore, SqlPresenceStore, presence_migration,
    };
    use serde_json::json;

    let _migration_lock_guard = MYSQL_MIGRATION_TEST_GUARD.lock().await;
    let (_node, backend, _config) = start_mysql_node().await;
    Migrator::new()
        .add_migration(presence_migration(rume::persistence::SqlDialect::MySql))
        .run_pending_backend(&backend)
        .await
        .expect("apply presence migration");

    let store = SqlPresenceStore::new(backend.clone()).with_default_ttl(Duration::from_secs(30));

    // Why: drive a scoped TestClock instead of sleeping, and backdate rows with
    // direct SQL where the expiry must be observed by the lazy prune path.
    let clock = Arc::new(TestClock::frozen_at(rume_foundation::time::now()));
    scope(clock.clone(), async {
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "name": "A" })),
            )
            .await
            .expect("join acme");
        store
            .join(
                "other",
                "presence-teams.7",
                Member::new("user-2", json!({ "name": "B" })),
            )
            .await
            .expect("join other tenant");
        store
            .join("acme", "presence-teams.8", Member::new("user-3", json!({})))
            .await
            .expect("join other channel");

        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("acme members"),
            vec![Member::new("user-1", json!({ "name": "A" }))],
            "members must be scoped to tenant and channel"
        );
        assert_eq!(
            store
                .members("other", "presence-teams.7")
                .await
                .expect("other tenant members"),
            vec![Member::new("user-2", json!({ "name": "B" }))]
        );
        assert_eq!(
            store
                .members("acme", "presence-teams.8")
                .await
                .expect("other channel members"),
            vec![Member::new("user-3", json!({}))]
        );

        // Re-join replaces the stored payload for the same member.
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "name": "A", "version": 2 })),
            )
            .await
            .expect("rejoin");
        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members after rejoin"),
            vec![Member::new("user-1", json!({ "name": "A", "version": 2 }))]
        );

        // Heartbeat extends the TTL beyond the original expiry.
        clock.advance(Duration::from_secs(20));
        store
            .heartbeat(
                "acme",
                "presence-teams.7",
                "user-1",
                Duration::from_secs(30),
            )
            .await
            .expect("heartbeat");
        clock.advance(Duration::from_secs(20));
        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members after heartbeat")
                .len(),
            1,
            "heartbeat must extend the member beyond the original TTL"
        );

        // Backdate the row: the next read prunes it and heartbeat reports NotJoined.
        backend
            .execute(
                "UPDATE rume_presence_members SET expires_at = 0 \
                 WHERE tenant_id = 'acme' AND channel = 'presence-teams.7' \
                 AND member_id = 'user-1'",
            )
            .await
            .expect("backdate presence expiry");
        assert!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("expired members")
                .is_empty()
        );
        assert_eq!(
            store
                .heartbeat(
                    "acme",
                    "presence-teams.7",
                    "user-1",
                    Duration::from_secs(30),
                )
                .await,
            Err(PresenceError::NotJoined)
        );

        // Leave is idempotent.
        store
            .leave("acme", "presence-teams.8", "user-3")
            .await
            .expect("leave");
        store
            .leave("acme", "presence-teams.8", "user-3")
            .await
            .expect("idempotent leave");
        assert!(
            store
                .members("acme", "presence-teams.8")
                .await
                .expect("members after leave")
                .is_empty()
        );

        // At t+40s the remaining member (joined at t0 with a 30s TTL) is expired.
        assert_eq!(store.purge_expired().await.expect("purge"), 1);
        assert_eq!(store.purge_expired().await.expect("second purge"), 0);
    })
    .await;
}

#[tokio::test]
async fn test_mysql_sql_batch_store_conformance() {
    let (_db_name, config) = common::containers::create_isolated_mysql_db().await;
    let backend = rume::persistence::MysqlBackend::new(&config).expect("mysql backend");
    crate::common::batches::sql_batch_store_round_trip(backend).await;
}
