#![cfg(feature = "sqlite")]

use axum::Json;
use axum::http::StatusCode;
use axum::routing::post;
use rume::persistence::{
    DatabaseBackend, DatabaseConfig, DatabasePool, DatabaseTransaction, Migration, Migrator,
    PersistenceError, SqlDialect, SqliteBackend,
};
use rume::prelude::*;
use rume::routing::HealthCheck;
use rume::routing::HealthStatus;
use rume::testing::{RumeTestingExt, TestApp};

/// Builds a migrator containing the core and audit subsystem migrations for `dialect`.
fn core_migrator(dialect: SqlDialect) -> Migrator {
    Migrator::new()
        .add_migrations(rume::persistence::migration::core_migrations(dialect))
        .add_migrations(rume::persistence::migration::audit_migrations(dialect))
}

#[tokio::test]
async fn pool_lifecycle_and_capacity_limits() {
    let config = DatabaseConfig::new("memory://test")
        .with_min_connections(2)
        .with_max_connections(2);

    let db = SqliteBackend::in_memory().await.unwrap();
    let pool = DatabasePool::new(db, config);

    let status = pool.status();
    assert_eq!(status.leased_connections, 0);
    assert_eq!(status.active_connections, 0);
    assert_eq!(status.total_connections, 1);
    assert_eq!(status.max_connections, 2);
    assert!(!status.is_closed);

    // Acquire lease 1
    let lease1 = pool.acquire_lease().expect("lease 1 should succeed");
    assert_eq!(pool.status().leased_connections, 1);
    assert_eq!(pool.status().active_connections, 0);

    // Acquire lease 2
    let lease2 = pool.acquire_lease().expect("lease 2 should succeed");
    assert_eq!(pool.status().leased_connections, 2);
    assert_eq!(pool.status().active_connections, 0);

    // Pool is now at max capacity; next acquisition must fail with PoolExhausted
    let lease3 = pool.acquire_lease();
    match lease3 {
        Err(PersistenceError::PoolExhausted { active, max }) => {
            assert_eq!(active, 2);
            assert_eq!(max, 2);
        }
        _ => panic!("expected PoolExhausted error"),
    }

    // Dropping lease 2 frees capacity
    drop(lease2);
    assert_eq!(pool.status().leased_connections, 1);

    let lease2_retry = pool.acquire_lease().expect("should acquire after release");
    assert_eq!(pool.status().leased_connections, 2);

    drop(lease1);
    drop(lease2_retry);
    assert_eq!(pool.status().leased_connections, 0);

    // Closing the pool prevents further acquisitions
    pool.close();
    assert!(pool.status().is_closed);
    match pool.acquire_lease() {
        Err(PersistenceError::Closed) => {}
        _ => panic!("expected Closed error on closed pool"),
    }
}

#[tokio::test]
async fn explicit_transaction_commit_and_rollback() {
    let backend = SqliteBackend::in_memory().await.expect("sqlite in memory");
    backend
        .execute("CREATE TABLE users (id TEXT PRIMARY KEY, name TEXT NOT NULL);")
        .await
        .unwrap();
    let pool = DatabasePool::new(backend, DatabaseConfig::default());

    // 1. Successful transaction commits
    let res: Result<String, PersistenceError> = pool
        .transaction(|tx| async move {
            tx.execute("INSERT INTO users (id, name) VALUES ('user:1', 'alice');")
                .await?;
            tx.execute("INSERT INTO users (id, name) VALUES ('user:2', 'bob');")
                .await?;
            Ok("created".to_string())
        })
        .await;

    assert_eq!(res.unwrap(), "created");

    // Verify values were committed
    let val1 = pool
        .backend()
        .query_scalar("SELECT name FROM users WHERE id = 'user:1';")
        .await
        .unwrap();
    let val2 = pool
        .backend()
        .query_scalar("SELECT name FROM users WHERE id = 'user:2';")
        .await
        .unwrap();
    assert_eq!(val1.as_deref(), Some("alice"));
    assert_eq!(val2.as_deref(), Some("bob"));

    // 2. Failed transaction rolls back without mutating committed state
    let rollback_res: Result<(), PersistenceError> = pool
        .transaction(|tx| async move {
            tx.execute("INSERT INTO users (id, name) VALUES ('user:1', 'malory');")
                .await?;
            tx.execute("INSERT INTO users (id, name) VALUES ('user:3', 'charlie');")
                .await?;
            Err(PersistenceError::TransactionError("forced failure".into()))
        })
        .await;

    assert!(rollback_res.is_err());

    // user:1 should retain its original committed value 'alice', and user:3 must not exist
    let val1_after = pool
        .backend()
        .query_scalar("SELECT name FROM users WHERE id = 'user:1';")
        .await
        .unwrap();
    let val3_after = pool
        .backend()
        .query_scalar("SELECT name FROM users WHERE id = 'user:3';")
        .await
        .unwrap();
    assert_eq!(val1_after.as_deref(), Some("alice"));
    assert_eq!(val3_after, None);
}

#[tokio::test]
async fn migrations_apply_rollback_and_preflight_verification() {
    let backend = SqliteBackend::in_memory().await.expect("in-memory sqlite");

    let migrator = Migrator::new()
        .add_migration(
            Migration::from_sql(
                "001_create_accounts",
                "create accounts table",
                "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER);",
            )
            .with_down("DROP TABLE accounts;"),
        )
        .add_migration(
            Migration::from_sql(
                "002_create_transactions",
                "create transactions table",
                "CREATE TABLE transactions (id INTEGER PRIMARY KEY, account_id INTEGER);",
            )
            .with_down("DROP TABLE transactions;"),
        );

    // Run pending migrations
    let summary = migrator.run_pending_backend(&backend).await.unwrap();
    assert_eq!(summary.applied.len(), 2);
    assert_eq!(summary.applied[0], "001_create_accounts");
    assert_eq!(summary.applied[1], "002_create_transactions");

    // Running pending again is idempotent
    let summary2 = migrator.run_pending_backend(&backend).await.unwrap();
    assert_eq!(summary2.applied.len(), 0);

    // Rollback last migration
    let rolled_back = migrator.rollback_last_backend(&backend).await.unwrap();
    assert_eq!(rolled_back.as_deref(), Some("002_create_transactions"));
}

#[tokio::test]
async fn irreversible_migration_rollback_fails_closed() {
    let backend = SqliteBackend::in_memory().await.expect("sqlite in memory");
    backend
        .execute("CREATE TABLE legacy_data (id INT);")
        .await
        .unwrap();

    let migrator = Migrator::new().add_migration(Migration::from_sql(
        "001_irreversible_drop",
        "drop legacy table",
        "DROP TABLE legacy_data;",
    ));

    migrator.run_pending_backend(&backend).await.unwrap();

    // Attempt rollback: must fail closed and NOT unmark the migration
    let res = migrator.rollback_last_backend(&backend).await;
    assert!(res.is_err());
    let err = res.unwrap_err();
    assert!(
        matches!(err, PersistenceError::IrreversibleMigration(ref id) if id == "001_irreversible_drop")
    );
}

#[tokio::test]
async fn health_check_reports_pool_status_and_failures() {
    let db = SqliteBackend::in_memory().await.unwrap();
    let pool = DatabasePool::new(db.clone(), DatabaseConfig::default());
    let hc = pool.health_check("primary_db");

    // Initially healthy
    let result = hc.run().await;
    assert_eq!(result.status, HealthStatus::Ok);
    assert_eq!(result.name, "primary_db");
    assert_eq!(
        result.meta.get("active_connections").unwrap(),
        &serde_json::json!(0)
    );

    // Pool closed
    pool.close();
    let result_closed = hc.run().await;
    assert_eq!(result_closed.status, HealthStatus::Failed);
    assert_eq!(result_closed.message, "database pool is closed");
}

#[derive(Clone)]
struct BillingModule {
    pool: DatabasePool<SqliteBackend>,
    migrator: Migrator,
}

impl BillingModule {
    async fn new() -> Self {
        let backend = SqliteBackend::in_memory().await.expect("in-memory sqlite");
        let migrator = Migrator::new().add_migration(Migration::from_sql(
            "001_billing_accounts",
            "setup billing accounts",
            "CREATE TABLE IF NOT EXISTS accounts (id TEXT PRIMARY KEY, balance TEXT NOT NULL);",
        ));
        Self {
            pool: DatabasePool::new(backend, DatabaseConfig::default()),
            migrator,
        }
    }
}

impl Module for BillingModule {
    fn name(&self) -> &'static str {
        "billing"
    }

    fn on_start<'a>(
        &'a self,
        _ctx: &'a ModuleContext,
    ) -> rume::module::BoxFuture<'a, rume::module::ModuleHookResult> {
        Box::pin(async move {
            self.migrator
                .run_pending_backend(self.pool.backend())
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn on_shutdown<'a>(&'a self, _ctx: &'a ModuleContext) -> rume::module::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.pool.close();
        })
    }

    fn register_routes(&self, router: rume::routing::Router) -> rume::routing::Router {
        let pool = self.pool.clone();

        router.route(
            "/billing/accounts",
            post(move |Json(payload): Json<serde_json::Value>| {
                let pool = pool.clone();
                async move {
                    let id = payload["id"].as_str().unwrap_or("unknown").to_string();
                    let balance = payload["balance"].as_str().unwrap_or("0").to_string();
                    let id_val = id.clone();

                    let res = pool
                        .transaction(move |tx| async move {
                            let stmt = format!(
                                "INSERT INTO accounts (id, balance) VALUES ('{id_val}', '{balance}');"
                            );
                            tx.execute(&stmt).await?;
                            Ok::<_, PersistenceError>(())
                        })
                        .await;

                    match res {
                        Ok(()) => (
                            StatusCode::CREATED,
                            Json(serde_json::json!({ "created": id })),
                        ),
                        Err(err) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "error": err.to_string() })),
                        ),
                    }
                }
            }),
        )
    }
}

#[tokio::test]
async fn module_persistence_end_to_end() {
    let billing = BillingModule::new().await;
    let test_app = Rume::new()
        .register_module(billing)
        .build_test_app()
        .await
        .expect("app should build");

    let res = test_app
        .post_json("/billing/accounts", r#"{"id":"acc_42","balance":"1500"}"#)
        .await;

    assert_eq!(res.status(), StatusCode::CREATED);
    let val: serde_json::Value = serde_json::from_str(&TestApp::body_text(res).await).unwrap();
    assert_eq!(val["created"], "acc_42");
}

#[tokio::test]
async fn pool_acquire_timeout_and_graceful_drain() {
    use std::time::Duration;

    let config = DatabaseConfig::new("memory://test")
        .with_min_connections(1)
        .with_max_connections(1)
        .with_connect_timeout(1);

    let pool = DatabasePool::new(SqliteBackend::in_memory().await.unwrap(), config);

    // Hold the single available connection permit
    let lease1 = pool
        .acquire_lease_timeout(Duration::from_millis(50))
        .await
        .expect("first lease should succeed");

    // Second acquisition times out waiting for permit
    let timeout_res = pool.acquire_lease_timeout(Duration::from_millis(20)).await;
    assert!(matches!(timeout_res, Err(PersistenceError::Timeout)));

    // Spawn async release after yielding to allow acquirer to queue
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        drop(lease1);
    });

    // Third acquisition waits and successfully acquires once lease1 drops
    let lease2 = pool
        .acquire_lease_timeout(Duration::from_millis(150))
        .await
        .expect("should acquire after permit freed");

    // Now test close_and_drain:
    // If lease2 is held, close_and_drain times out if timeout is too short
    let drained_early = pool.close_and_drain(Duration::from_millis(10)).await;
    assert!(!drained_early, "should not drain while lease is active");

    drop(lease2);

    let drained_clean = pool.close_and_drain(Duration::from_millis(50)).await;
    assert!(drained_clean, "should cleanly drain once lease is released");
    assert!(pool.status().is_closed);
    assert!(pool.backend().is_closed());
    let ping_after = pool.backend().ping().await;
    assert!(matches!(ping_after, Err(PersistenceError::Closed)));
}

#[tokio::test]
async fn test_persistence_via_rume_test_harness() {
    use rume::testing::RumeTestHarness;

    let harness = RumeTestHarness::in_memory()
        .await
        .expect("in-memory harness init")
        .with_router(axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" })));

    let resp = harness.get("/ping").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(TestApp::body_text(resp).await, "pong");

    let count = harness
        .execute("CREATE TABLE harness_users (id INT, name TEXT);")
        .await
        .unwrap();
    assert_eq!(count, 0);

    harness
        .execute("INSERT INTO harness_users VALUES (1, 'alice');")
        .await
        .unwrap();
    let name = harness
        .query_scalar("SELECT name FROM harness_users WHERE id = 1;")
        .await
        .unwrap();
    assert_eq!(name, Some("alice".to_string()));
}

#[tokio::test]
async fn migration_checksum_mismatch_fails_closed_in_preflight_and_runner() {
    let backend = SqliteBackend::in_memory().await.expect("sqlite in memory");

    let initial_migrator = Migrator::new().add_migration(
        Migration::from_sql(
            "20261104_001_initial_schema",
            "Initial schema definition",
            "CREATE TABLE items (id TEXT PRIMARY KEY, count INTEGER NOT NULL);",
        )
        .with_down("DROP TABLE items;"),
    );

    // Apply valid migration
    let summary = initial_migrator
        .run_pending_backend(&backend)
        .await
        .unwrap();
    assert_eq!(summary.applied.len(), 1);

    // Preflight check succeeds with matching checksum
    initial_migrator
        .verify_no_pending_backend(&backend)
        .await
        .unwrap();

    // Now tamper with the migration script
    let tampered_migrator = Migrator::new().add_migration(
        Migration::from_sql(
            "20261104_001_initial_schema",
            "Initial schema definition with tampered DDL",
            "CREATE TABLE items (id TEXT PRIMARY KEY, count INTEGER NOT NULL, secret_backdoor TEXT);",
        )
        .with_down("DROP TABLE items;"),
    );

    // verify_no_pending_backend must reject the tampered migration
    let verify_res = tampered_migrator.verify_no_pending_backend(&backend).await;
    assert!(
        matches!(
            verify_res,
            Err(PersistenceError::MigrationChecksumMismatch { ref migration, ref expected, ref actual })
            if migration == "20261104_001_initial_schema" && expected != actual
        ),
        "verify_no_pending must detect checksum mismatch, got: {verify_res:?}"
    );

    // run_pending_backend must also refuse to run with tampered applied migration
    let run_res = tampered_migrator.run_pending_backend(&backend).await;
    assert!(
        matches!(
            run_res,
            Err(PersistenceError::MigrationChecksumMismatch { ref migration, .. })
            if migration == "20261104_001_initial_schema"
        ),
        "run_pending must detect checksum mismatch, got: {run_res:?}"
    );
}

#[tokio::test]
async fn test_migration_empty_checksum_rejected_fails_closed() {
    let backend = SqliteBackend::in_memory().await.expect("sqlite in memory");
    let migration_id = "20261104_001_empty_checksum_test";
    let migrator = Migrator::new().add_migration(
        Migration::from_sql(
            migration_id,
            "Schema with dummy table",
            "CREATE TABLE dummy_empty (id TEXT PRIMARY KEY);",
        )
        .with_down("DROP TABLE dummy_empty;"),
    );

    // Apply normally first
    let summary = migrator.run_pending_backend(&backend).await.unwrap();
    assert_eq!(summary.applied.len(), 1);

    // Manually tamper the recorded checksum in rume_migrations to be empty string ""
    backend
        .execute("UPDATE rume_migrations SET checksum = '' WHERE id = '20261104_001_empty_checksum_test';")
        .await
        .unwrap();

    // verify_no_pending_backend must fail closed rather than ignoring empty checksum
    let verify_res = migrator.verify_no_pending_backend(&backend).await;
    assert!(
        matches!(
            verify_res,
            Err(PersistenceError::MigrationChecksumMismatch { ref migration, ref actual, .. })
            if migration == migration_id && actual.is_empty()
        ),
        "verify_no_pending must reject empty stored checksum, got: {verify_res:?}"
    );

    // run_pending_backend must also fail closed
    let run_res = migrator.run_pending_backend(&backend).await;
    assert!(
        matches!(
            run_res,
            Err(PersistenceError::MigrationChecksumMismatch { ref migration, ref actual, .. })
            if migration == migration_id && actual.is_empty()
        ),
        "run_pending must reject empty stored checksum, got: {run_res:?}"
    );
}

#[tokio::test]
async fn migrator_with_rume_core_registers_and_applies_core_persistence() {
    let backend = SqliteBackend::in_memory().await.expect("sqlite in memory");

    let migrator = core_migrator(SqlDialect::Sqlite).add_migration(Migration::from_sql(
        "20261104_002_custom_app",
        "Application schema",
        "CREATE TABLE app_data (key TEXT PRIMARY KEY, val TEXT);",
    ));

    let summary = migrator.run_pending_backend(&backend).await.unwrap();
    assert_eq!(summary.applied.len(), 3);
    assert_eq!(
        summary.applied[0],
        rume::persistence::migration::RUME_CORE_MIGRATION_ID
    );
    assert_eq!(
        summary.applied[1],
        rume::persistence::migration::RUME_AUDIT_MIGRATION_ID
    );
    assert_eq!(summary.applied[2], "20261104_002_custom_app");

    migrator.verify_no_pending_backend(&backend).await.unwrap();
}

#[tokio::test]
async fn migrator_with_rume_core_checksum_unchanged_and_rollback_preserves_ledger() {
    let expected_digests = [
        (
            SqlDialect::Sqlite,
            "089cf2a10e1a27763d7af263900ff224e3951655d6fa029e11fc6471d5573d84",
        ),
        (
            SqlDialect::MySql,
            "ec8511c2d5c7dd2ca4b9e68b5f0a3f7da639bc86e04617854820959cc2f88d16",
        ),
        (
            SqlDialect::Postgres,
            "cc1b960472da3e3723fcfad0f97c331a17d8a996de5f077fce8016592ab8c62d",
        ),
    ];

    for (dialect, expected_core_checksum) in expected_digests {
        let migrator = core_migrator(dialect);
        assert_eq!(
            migrator.migrations().len(),
            2,
            "{dialect} core migrator must register 2 migrations"
        );
        assert_eq!(
            migrator.migrations()[0].id,
            rume::persistence::migration::RUME_CORE_MIGRATION_ID
        );
        assert_eq!(
            migrator.migrations()[0].checksum(),
            expected_core_checksum,
            "{dialect} RUME_CORE_MIGRATION_ID checksum must remain immutable"
        );
        assert_eq!(
            migrator.migrations()[1].id,
            rume::persistence::migration::RUME_AUDIT_MIGRATION_ID
        );
    }

    let backend = SqliteBackend::in_memory().await.expect("sqlite in memory");
    let migrator = core_migrator(SqlDialect::Sqlite);

    let summary = migrator.run_pending_backend(&backend).await.unwrap();
    assert_eq!(
        summary.applied,
        vec![
            rume::persistence::migration::RUME_CORE_MIGRATION_ID.to_string(),
            rume::persistence::migration::RUME_AUDIT_MIGRATION_ID.to_string(),
        ]
    );

    // Both rume_outbox and rume_audit_log must exist after applying core migrations.
    assert_eq!(
        backend
            .query_scalar("SELECT count(*) FROM rume_outbox")
            .await
            .unwrap()
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        backend
            .query_scalar("SELECT count(*) FROM rume_audit_log")
            .await
            .unwrap()
            .as_deref(),
        Some("0")
    );

    // Rolling back 20261104_002_rume_audit_schema must fail closed as IrreversibleMigration
    // so pre-existing audit history is never dropped (#13).
    let rb_audit_err = migrator
        .rollback_last_backend(&backend)
        .await
        .expect_err("audit migration must be irreversible");
    assert!(
        matches!(
            rb_audit_err,
            rume::persistence::PersistenceError::IrreversibleMigration(ref id)
                if id == rume::persistence::migration::RUME_AUDIT_MIGRATION_ID
        ),
        "expected IrreversibleMigration for audit schema, got {rb_audit_err:?}"
    );
    assert_eq!(
        backend
            .query_scalar("SELECT count(*) FROM rume_audit_log")
            .await
            .unwrap()
            .as_deref(),
        Some("0"),
        "rume_audit_log must survive rejected rollback"
    );

    // Upgrade scenario: pre-existing rume_audit_log populated via SqlAuditLogger::init_table()
    // plus an already-applied app migration before upgrading to with_rume_core (#13 & #17).
    let upgrade_backend = SqliteBackend::in_memory().await.expect("sqlite in memory");
    upgrade_backend
        .execute(rume::sql::SQLITE_AUDIT_SCHEMA)
        .await
        .expect("pre-create rume_audit_log");
    upgrade_backend
        .record_audit_log(
            "pre-upgrade-1",
            "login",
            "session",
            "ok",
            Some("alice"),
            None,
            None,
            "{}",
            1700000000,
        )
        .await
        .expect("seed pre-existing audit record");

    let app_m = Migration::from_sql(
        "20261105_001_app_items",
        "App items table",
        "CREATE TABLE app_items (id INTEGER PRIMARY KEY);",
    )
    .with_down("DROP TABLE app_items;");
    // Apply app_m first on the pre-upgrade DB.
    Migrator::new()
        .add_migration(app_m.clone())
        .run_pending_backend(&upgrade_backend)
        .await
        .expect("apply pre-upgrade app migration");

    // Upgrade to with_rume_core + app_m: core and audit apply AFTER app_m.
    let upgraded_migrator = core_migrator(SqlDialect::Sqlite).add_migration(app_m);
    let upgraded = upgraded_migrator
        .run_pending_backend(&upgrade_backend)
        .await
        .expect("apply core and audit on upgraded DB");
    assert_eq!(
        upgraded.applied,
        vec![
            rume::persistence::migration::RUME_CORE_MIGRATION_ID.to_string(),
            rume::persistence::migration::RUME_AUDIT_MIGRATION_ID.to_string(),
        ]
    );

    // Rollback must target RUME_AUDIT_MIGRATION_ID (the actually most-recently-applied migration,
    // NOT app_m!) and fail closed with IrreversibleMigration, keeping both app_items and the
    // pre-existing audit record intact.
    let upgrade_rb_err = upgraded_migrator
        .rollback_last_backend(&upgrade_backend)
        .await
        .expect_err("rollback must target most-recently-applied audit migration and fail closed");
    assert!(matches!(
        upgrade_rb_err,
        rume::persistence::PersistenceError::IrreversibleMigration(ref id)
            if id == rume::persistence::migration::RUME_AUDIT_MIGRATION_ID
    ));
    assert_eq!(
        upgrade_backend
            .query_scalar("SELECT count(*) FROM rume_audit_log WHERE id = 'pre-upgrade-1'")
            .await
            .unwrap()
            .as_deref(),
        Some("1"),
        "pre-existing audit record must remain intact"
    );
    assert_eq!(
        upgrade_backend
            .query_scalar("SELECT count(*) FROM app_items")
            .await
            .unwrap()
            .as_deref(),
        Some("0"),
        "earlier app_items migration must not be rolled back ahead of audit"
    );

    // Core-only rollback still preserves rume_migrations ledger with 0 rows.
    let core_only_backend = SqliteBackend::in_memory().await.expect("sqlite in memory");
    let core_only = Migrator::new().add_migration(migrator.migrations()[0].clone());
    core_only
        .run_pending_backend(&core_only_backend)
        .await
        .expect("apply core only");
    let rb_core = core_only
        .rollback_last_backend(&core_only_backend)
        .await
        .unwrap();
    assert_eq!(
        rb_core.as_deref(),
        Some(rume::persistence::migration::RUME_CORE_MIGRATION_ID)
    );
    assert!(
        core_only_backend
            .query_scalar("SELECT count(*) FROM rume_outbox")
            .await
            .is_err(),
        "rume_outbox must be dropped on core rollback"
    );
    assert_eq!(
        core_only_backend
            .query_scalar("SELECT count(*) FROM rume_migrations")
            .await
            .unwrap()
            .as_deref(),
        Some("0"),
        "rume_migrations ledger must remain queryable with 0 rows after full rollback"
    );
    assert!(
        core_only
            .applied_migrations(&core_only_backend)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        core_only
            .rollback_last_backend(&core_only_backend)
            .await
            .unwrap(),
        None
    );
}

#[derive(Debug, PartialEq, Eq)]
struct TestItem {
    id: String,
    title: String,
    count: i64,
    active: bool,
    note: Option<String>,
}

impl rume::persistence::row::FromRow for TestItem {
    fn from_row(row: &rume::persistence::row::DbRow) -> Result<Self, PersistenceError> {
        Ok(Self {
            id: row.get("id")?,
            title: row.get("title")?,
            count: row.get("count")?,
            active: row.get("active")?,
            note: row.get_opt("note")?,
        })
    }
}

#[tokio::test]
async fn test_db_row_and_from_row_query_operations() {
    let backend = SqliteBackend::in_memory().await.unwrap();
    let config = DatabaseConfig::new("memory://test");
    let pool = DatabasePool::new(backend, config);

    pool.execute(
        "CREATE TABLE items (id TEXT PRIMARY KEY, title TEXT NOT NULL, count INTEGER NOT NULL, active BOOLEAN NOT NULL, note TEXT);"
    ).await.unwrap();

    let query_insert = rume::persistence::SqlQuery::new(
        "items.insert",
        "sql/items/insert.sql",
        None,
        "INSERT INTO items (id, title, count, active, note) VALUES (?1, ?2, ?3, ?4, ?5);",
    );

    let query_find = rume::persistence::SqlQuery::new(
        "items.find",
        "sql/items/find.sql",
        None,
        "SELECT id, title, count, active, note FROM items WHERE id = ?1;",
    );

    let query_list = rume::persistence::SqlQuery::new(
        "items.list",
        "sql/items/list.sql",
        None,
        "SELECT id, title, count, active, note FROM items ORDER BY count ASC;",
    );

    // 1. Insert via query_insert.execute_pool
    let affected = query_insert
        .execute_pool(
            &pool,
            &rume::params!["item-1", "First Item", 10i64, true, "First note"],
        )
        .await
        .unwrap();
    assert_eq!(affected, 1);

    // 2. Insert second item in transaction
    let tx = pool.backend().begin_transaction().await.unwrap();
    let affected_tx = query_insert
        .execute(
            &tx,
            &rume::params![
                "item-2",
                "Second Item",
                20i64,
                false,
                None as Option<String>
            ],
        )
        .await
        .unwrap();
    assert_eq!(affected_tx, 1);
    tx.commit().await.unwrap();

    // 3. fetch_one_as
    let item1: TestItem = query_find
        .fetch_one_as(&pool, &rume::params!["item-1"])
        .await
        .unwrap();
    assert_eq!(
        item1,
        TestItem {
            id: "item-1".into(),
            title: "First Item".into(),
            count: 10,
            active: true,
            note: Some("First note".into()),
        }
    );

    // 4. fetch_optional_as
    let item2: Option<TestItem> = query_find
        .fetch_optional_as(&pool, &rume::params!["item-2"])
        .await
        .unwrap();
    assert_eq!(
        item2,
        Some(TestItem {
            id: "item-2".into(),
            title: "Second Item".into(),
            count: 20,
            active: false,
            note: None,
        })
    );

    let missing: Option<TestItem> = query_find
        .fetch_optional_as(&pool, &rume::params!["item-999"])
        .await
        .unwrap();
    assert_eq!(missing, None);

    // 5. fetch_all_as
    let all: Vec<TestItem> = query_list.fetch_all_as(&pool, &[]).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, "item-1");
    assert_eq!(all[1].id, "item-2");

    // 6. Direct pool fetch_all_as
    let direct_all: Vec<TestItem> = pool
        .fetch_all_as(
            "SELECT id, title, count, active, note FROM items ORDER BY count ASC",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(direct_all.len(), 2);
}
