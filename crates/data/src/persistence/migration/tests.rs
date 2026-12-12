use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::preflight::{
    MYSQL_CLOCK, MYSQL_CORE_DOWN, MYSQL_MIGRATION_DELETE, MYSQL_MIGRATION_FIND_CHECKSUM,
    MYSQL_MIGRATION_INSERT, PG_CORE_DOWN, SQLITE_CORE_DOWN, select_rollback_target,
};
use super::*;
use crate::persistence::backend::{BoxFuture, DatabaseBackend, DatabaseTransaction, DbValue};
use crate::persistence::builder::SqlDialect;
use crate::persistence::error::PersistenceError;
use crate::persistence::row::DbRow;

#[derive(Debug, Clone)]
struct MockMysqlTx;

impl DatabaseTransaction for MockMysqlTx {
    fn dialect(&self) -> SqlDialect {
        SqlDialect::MySql
    }

    fn execute_params(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        Box::pin(async { Err(PersistenceError::TransactionError("unexpected tx".into())) })
    }

    fn query_scalar_params(
        &self,
        _query: &str,
        _params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        Box::pin(async { Err(PersistenceError::TransactionError("unexpected tx".into())) })
    }

    fn fetch_all(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        Box::pin(async { Err(PersistenceError::TransactionError("unexpected tx".into())) })
    }

    fn fetch_optional(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        Box::pin(async { Err(PersistenceError::TransactionError("unexpected tx".into())) })
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async {
            Err(PersistenceError::TransactionError(
                "unexpected commit".into(),
            ))
        })
    }

    fn rollback(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async {
            Err(PersistenceError::TransactionError(
                "unexpected rollback".into(),
            ))
        })
    }
}

#[derive(Debug, Clone, Default)]
struct MockMysqlBackend {
    executed_sql: Arc<Mutex<Vec<String>>>,
    ledger: Arc<Mutex<BTreeMap<String, String>>>,
    begin_tx_calls: Arc<Mutex<usize>>,
}

impl DatabaseBackend for MockMysqlBackend {
    type Transaction = MockMysqlTx;

    fn dialect(&self) -> SqlDialect {
        SqlDialect::MySql
    }

    fn ping(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async { Ok(()) })
    }

    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        let statement = statement.to_string();
        let params = params.to_vec();
        let executed_sql = Arc::clone(&self.executed_sql);
        let ledger = Arc::clone(&self.ledger);
        Box::pin(async move {
            executed_sql.lock().unwrap().push(statement.clone());
            if statement.contains("FAIL_MIGRATION") {
                return Err(PersistenceError::QueryFailed("simulated failure".into()));
            }
            if statement == MYSQL_MIGRATION_INSERT {
                if let (Some(DbValue::Text(id)), Some(DbValue::Text(checksum))) =
                    (params.first(), params.get(3))
                {
                    ledger.lock().unwrap().insert(id.clone(), checksum.clone());
                }
            } else if statement == MYSQL_MIGRATION_DELETE
                && let Some(DbValue::Text(id)) = params.first()
            {
                ledger.lock().unwrap().remove(id);
            }
            Ok(1)
        })
    }

    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        let query = query.to_string();
        let params = params.to_vec();
        let executed_sql = Arc::clone(&self.executed_sql);
        let ledger = Arc::clone(&self.ledger);
        Box::pin(async move {
            executed_sql.lock().unwrap().push(query.clone());
            if query == MYSQL_MIGRATION_FIND_CHECKSUM {
                if let Some(DbValue::Text(id)) = params.first() {
                    return Ok(ledger.lock().unwrap().get(id).cloned());
                }
            } else if query == MYSQL_CLOCK {
                return Ok(Some("1700000000".to_string()));
            }
            Ok(None)
        })
    }

    fn fetch_all(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_optional(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        Box::pin(async { Ok(None) })
    }

    fn begin_transaction(&self) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
        let calls = Arc::clone(&self.begin_tx_calls);
        Box::pin(async move {
            *calls.lock().unwrap() += 1;
            Err(PersistenceError::TransactionError(
                "MySQL migrations must not call begin_transaction()".into(),
            ))
        })
    }
}

#[test]
fn core_down_scripts_never_drop_ledger_or_audit_tables() {
    for (dialect, sql) in [
        ("postgres", PG_CORE_DOWN),
        ("mysql", MYSQL_CORE_DOWN),
        ("sqlite", SQLITE_CORE_DOWN),
    ] {
        assert!(
            !sql.contains("rume_migrations"),
            "{dialect} core_down.sql must not drop rume_migrations"
        );
        assert!(
            !sql.contains("rume_audit_log"),
            "{dialect} core_down.sql must not drop rume_audit_log"
        );
    }
}

#[test]
fn core_and_audit_migrations_register_ahead_of_app_migrations() {
    // Pin the exact SHA-256 checksums of `20261104_001_rume_core_schemas` per dialect so any
    // accidental SQL edit that would trigger `MigrationChecksumMismatch` on deployed databases
    // fails this test immediately.
    let expected_core_checksums = [
        (
            SqlDialect::Postgres,
            "cc1b960472da3e3723fcfad0f97c331a17d8a996de5f077fce8016592ab8c62d",
        ),
        (
            SqlDialect::MySql,
            "ec8511c2d5c7dd2ca4b9e68b5f0a3f7da639bc86e04617854820959cc2f88d16",
        ),
        (
            SqlDialect::Sqlite,
            "089cf2a10e1a27763d7af263900ff224e3951655d6fa029e11fc6471d5573d84",
        ),
    ];

    for (dialect, expected_checksum) in expected_core_checksums {
        let migrator = Migrator::new()
            .add_migrations(core_migrations(dialect))
            .add_migrations(audit_migrations(dialect))
            .add_migration(Migration::from_sql(
                "20261105_001_app",
                "App migration",
                "CREATE TABLE app_items (id INT);",
            ));

        let migrations = migrator.migrations();
        assert_eq!(
            migrations.len(),
            3,
            "{dialect} must register 2 core migrations before app migrations"
        );
        assert_eq!(migrations[0].id, RUME_CORE_MIGRATION_ID);
        assert_eq!(
            migrations[0].checksum(),
            expected_checksum,
            "{dialect} {RUME_CORE_MIGRATION_ID} checksum must remain immutable for existing databases"
        );
        assert_eq!(migrations[1].id, RUME_AUDIT_MIGRATION_ID);
        assert!(
            migrations[1].down_sql.is_none(),
            "{dialect} audit migration must be irreversible to protect pre-existing audit history"
        );
        assert_eq!(migrations[2].id, "20261105_001_app");
    }
}

#[tokio::test]
async fn mysql_dialect_without_migration_lock_capability_fails_closed_before_mutation() {
    let backend = MockMysqlBackend::default();
    let migrator = Migrator::new().add_migration(
        Migration::from_sql("001_first", "first", "CREATE TABLE t1 (id INT);")
            .with_down("DROP TABLE t1;"),
    );

    let run_err = migrator
        .run_pending_backend(&backend)
        .await
        .expect_err("MySQL backend without migration lock capability must fail closed");
    assert!(matches!(run_err, PersistenceError::TransactionError(_)));
    assert!(
        backend.executed_sql.lock().unwrap().is_empty(),
        "no SQL must execute before acquiring MySQL migration lock"
    );
    assert_eq!(
        *backend.begin_tx_calls.lock().unwrap(),
        0,
        "run_pending_backend must fail before opening a transaction"
    );
    assert!(backend.ledger.lock().unwrap().is_empty());

    let rb_err = migrator
        .rollback_last_backend(&backend)
        .await
        .expect_err("MySQL rollback without migration lock capability must fail closed");
    assert!(matches!(rb_err, PersistenceError::TransactionError(_)));
    assert!(
        backend.executed_sql.lock().unwrap().is_empty(),
        "no SQL must execute during unlocked MySQL rollback"
    );
    assert_eq!(
        *backend.begin_tx_calls.lock().unwrap(),
        0,
        "rollback_last_backend must fail before opening a transaction"
    );
}

#[test]
fn select_rollback_target_prefers_actual_application_order_over_registry_order() {
    let migrations = vec![
        Migration::from_sql("core", "core", "SELECT 1;"),
        Migration::from_sql("audit", "audit", "SELECT 1;"),
        Migration::from_sql("app_a", "app_a", "SELECT 1;"),
    ];

    // Upgraded DB: core (order 1) and app_a (order 2) applied first, then audit (order 3)
    // applied in the same second. Even though `audit` precedes `app_a` in `migrations`,
    // actual application order selects `audit`.
    let applied = vec![
        ("audit".to_string(), 3, 1700000000),
        ("app_a".to_string(), 2, 1700000000),
        ("core".to_string(), 1, 1700000000),
    ];
    let target = select_rollback_target(&migrations, &applied).expect("target present");
    assert_eq!(target.id, "audit");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn rume_auth_migration_applies_and_rolls_back_on_sqlite() {
    let backend = crate::persistence::SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite");
    let migrator = Migrator::new().add_migrations(auth_migrations(SqlDialect::Sqlite));

    let summary = migrator
        .run_pending(&backend)
        .await
        .expect("auth migration applies");
    assert_eq!(
        summary.applied,
        vec![
            RUME_AUTH_MIGRATION_ID.to_string(),
            RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID.to_string(),
        ]
    );

    // Re-running is idempotent.
    let summary_again = migrator
        .run_pending(&backend)
        .await
        .expect("idempotent re-run succeeds");
    assert!(summary_again.applied.is_empty());

    // All 6 auth/tenancy tables exist.
    for table in [
        "rume_sessions",
        "rume_api_keys",
        "rume_roles",
        "rume_role_permissions",
        "rume_user_roles",
        "rume_tenants",
    ] {
        let found = backend
            .query_scalar_params(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
                &[DbValue::from(table)],
            )
            .await
            .expect("sqlite_master query");
        assert_eq!(found.as_deref(), Some(table), "expected table {table}");
    }

    // The first rollback removes the absolute-expiry column.
    let rolled_back = migrator
        .rollback_last(&backend)
        .await
        .expect("rollback succeeds");
    assert_eq!(
        rolled_back.as_deref(),
        Some(RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID)
    );

    // The second rollback drops all 6 tables cleanly.
    let rolled_back = migrator
        .rollback_last(&backend)
        .await
        .expect("rollback succeeds");
    assert_eq!(rolled_back.as_deref(), Some(RUME_AUTH_MIGRATION_ID));

    for table in [
        "rume_sessions",
        "rume_api_keys",
        "rume_roles",
        "rume_role_permissions",
        "rume_user_roles",
        "rume_tenants",
    ] {
        let found = backend
            .query_scalar_params(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
                &[DbValue::from(table)],
            )
            .await
            .expect("sqlite_master query after rollback");
        assert!(
            found.is_none(),
            "table {table} should be dropped on rollback"
        );
    }
}

#[test]
fn rume_core_and_audit_migration_checksums_remain_unchanged() {
    let sqlite_core = Migrator::new()
        .add_migrations(core_migrations(SqlDialect::Sqlite))
        .add_migrations(audit_migrations(SqlDialect::Sqlite));
    assert_eq!(sqlite_core.migrations().len(), 2);
    assert_eq!(sqlite_core.migrations()[0].id, RUME_CORE_MIGRATION_ID);
    assert_eq!(sqlite_core.migrations()[1].id, RUME_AUDIT_MIGRATION_ID);
    assert_ne!(
        sqlite_core.migrations()[0].checksum(),
        Migrator::new()
            .add_migrations(auth_migrations(SqlDialect::Sqlite))
            .migrations()[0]
            .checksum()
    );

    let combined = Migrator::new()
        .add_migrations(core_migrations(SqlDialect::Sqlite))
        .add_migrations(audit_migrations(SqlDialect::Sqlite))
        .add_migrations(auth_migrations(SqlDialect::Sqlite));
    assert_eq!(combined.migrations().len(), 4);
    assert_eq!(combined.migrations()[0].id, RUME_CORE_MIGRATION_ID);
    assert_eq!(combined.migrations()[1].id, RUME_AUDIT_MIGRATION_ID);
    assert_eq!(combined.migrations()[2].id, RUME_AUTH_MIGRATION_ID);
    assert_eq!(
        combined.migrations()[3].id,
        RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID
    );
    assert_eq!(
        combined.migrations()[0].checksum(),
        sqlite_core.migrations()[0].checksum()
    );
    assert_eq!(
        combined.migrations()[1].checksum(),
        sqlite_core.migrations()[1].checksum()
    );

    // Why pin: checksums are persisted in every database's migration ledger, so
    // a silent change breaks upgrades of existing deployments.
    for (dialect, expected) in [
        (
            SqlDialect::Sqlite,
            "688c39a4d28248f09440fe1a7b06865bd73b57cfd87f87877c5f4cc70ba39865",
        ),
        (
            SqlDialect::Postgres,
            "001f6ff0b6e8b3fa062844f0e27cbe4b7890ff2c05b89ec4e5ad7a97bcdca555",
        ),
        (
            SqlDialect::MySql,
            "964bebfe97daff92be849cee15e3d6d71c80c893d8bcd06ce34e6461176901c3",
        ),
    ] {
        let auth = Migrator::new().add_migrations(auth_migrations(dialect));
        assert_eq!(auth.migrations()[0].id, RUME_AUTH_MIGRATION_ID);
        assert_eq!(auth.migrations()[0].checksum(), expected, "{dialect:?}");
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_dirty_checksum_is_rejected_by_preflight_and_runner() {
    let backend = crate::persistence::SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite");
    let id = "20261201_001_dirty_checksum";
    let original = Migrator::new().add_migration(Migration::from_sql(
        id,
        "dirty checksum fixture",
        "CREATE TABLE dirty_items (id INTEGER PRIMARY KEY);",
    ));
    original.run_pending(&backend).await.expect("initial apply");
    original
        .verify_applied_checksums(&backend)
        .await
        .expect("matching checksum passes");

    // Same id, different definition: the ledger's stored checksum is now dirty.
    let tampered = Migrator::new().add_migration(Migration::from_sql(
        id,
        "dirty checksum fixture",
        "CREATE TABLE dirty_items (id INTEGER PRIMARY KEY, injected TEXT);",
    ));

    for res in [
        tampered.verify_applied_checksums(&backend).await,
        tampered.verify_no_pending_backend(&backend).await,
        tampered.run_pending_backend(&backend).await.map(|_| ()),
    ] {
        assert!(
            matches!(
                res,
                Err(PersistenceError::MigrationChecksumMismatch {
                    ref migration,
                    ref expected,
                    ref actual,
                }) if migration == id && expected != actual
            ),
            "dirty checksum must be rejected, got: {res:?}"
        );
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_out_of_order_application_is_detected_via_applied_order() {
    let backend = crate::persistence::SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite");
    let high = Migration::from_sql(
        "20261202_002_high",
        "higher version applied first",
        "CREATE TABLE high_items (id INTEGER PRIMARY KEY);",
    )
    .with_down("DROP TABLE high_items;");
    let low = Migration::from_sql(
        "20261202_001_low",
        "lower version applied later",
        "CREATE TABLE low_items (id INTEGER PRIMARY KEY);",
    )
    .with_down("DROP TABLE low_items;");

    Migrator::new()
        .add_migration(high.clone())
        .run_pending(&backend)
        .await
        .expect("apply higher version first");

    // Registry order is ascending by version, but the lower version is still pending.
    let migrator = Migrator::new()
        .add_migration(low.clone())
        .add_migration(high.clone());
    let summary = migrator
        .run_pending(&backend)
        .await
        .expect("apply lower version later");
    assert_eq!(summary.applied, vec![low.id.clone()]);

    // Version order says low < high, but `applied_order` records the real application order.
    let applied = migrator
        .applied_migrations(&backend)
        .await
        .expect("applied rows");
    assert_eq!(
        applied
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec![high.id.as_str(), low.id.as_str()]
    );

    let high_order = backend
        .query_scalar("SELECT applied_order FROM rume_migrations WHERE id = '20261202_002_high';")
        .await
        .unwrap();
    let low_order = backend
        .query_scalar("SELECT applied_order FROM rume_migrations WHERE id = '20261202_001_low';")
        .await
        .unwrap();
    assert_eq!(high_order.as_deref(), Some("1"));
    assert_eq!(low_order.as_deref(), Some("2"));

    // Rollback follows `applied_order`, not the version number.
    let rolled_back = migrator
        .rollback_last(&backend)
        .await
        .expect("rollback latest");
    assert_eq!(rolled_back.as_deref(), Some(low.id.as_str()));
    assert!(
        backend
            .query_scalar("SELECT count(*) FROM low_items")
            .await
            .is_err(),
        "lower-version table must be dropped by rollback"
    );
    assert_eq!(
        backend
            .query_scalar("SELECT count(*) FROM high_items")
            .await
            .unwrap()
            .as_deref(),
        Some("0"),
        "higher-version table must survive rollback of the later migration"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_partial_failure_rolls_back_ledger_and_is_retryable() {
    let backend = crate::persistence::SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite");
    backend
        .execute(migrations_schema_ddl(SqlDialect::Sqlite))
        .await
        .expect("pre-create ledger table");

    let first = Migration::from_sql(
        "20261203_001_first",
        "first migration succeeds",
        "CREATE TABLE first_ok (id INTEGER PRIMARY KEY);",
    );
    let broken = Migration::from_sql(
        "20261203_002_broken",
        "second migration fails midway",
        "CREATE TABLE broken_partial (id INTEGER PRIMARY KEY); INSERT INTO missing_table (id) VALUES (1);",
    );

    let failing = Migrator::new()
        .add_migration(first.clone())
        .add_migration(broken.clone());
    let err = failing
        .run_pending(&backend)
        .await
        .expect_err("mid-run failure must surface");
    assert!(
        matches!(
            err,
            PersistenceError::MigrationError { ref migration, .. } if migration == &broken.id
        ),
        "unexpected error: {err:?}"
    );

    // The SQLite run is one transaction: neither the successful nor the failed migration is
    // recorded, and the failed migration's partial DDL is rolled back.
    assert_eq!(
        backend
            .query_scalar("SELECT COUNT(*) FROM rume_migrations")
            .await
            .unwrap()
            .as_deref(),
        Some("0")
    );
    for table in ["first_ok", "broken_partial"] {
        let found = backend
            .query_scalar_params(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
                &[DbValue::from(table)],
            )
            .await
            .unwrap();
        assert!(
            found.is_none(),
            "{table} must be rolled back with the failed run"
        );
    }

    // Fixing the failed migration and retrying succeeds because no dirty checksum was recorded.
    let fixed = Migration::from_sql(
        broken.id.clone(),
        broken.description.clone(),
        "CREATE TABLE broken_partial (id INTEGER PRIMARY KEY);",
    );
    let retry = Migrator::new().add_migration(first).add_migration(fixed);
    let summary = retry
        .run_pending(&backend)
        .await
        .expect("retry after fixing the failed migration");
    assert_eq!(
        summary.applied,
        vec![
            "20261203_001_first".to_string(),
            "20261203_002_broken".to_string()
        ]
    );
    assert_eq!(
        backend
            .query_scalar("SELECT COUNT(*) FROM rume_migrations")
            .await
            .unwrap()
            .as_deref(),
        Some("2")
    );
    retry
        .verify_no_pending(&backend)
        .await
        .expect("ledger is consistent after retry");
}

#[tokio::test]
async fn read_only_inspection_never_creates_the_ledger() {
    use crate::persistence::SqliteBackend;

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    let migrator = Migrator::new().add_migration(Migration::from_sql(
        "20261206_001_app",
        "app",
        "CREATE TABLE app_items (id INT);",
    ));

    assert_eq!(
        migrator
            .pending_migrations(&backend)
            .await
            .expect("pending"),
        vec!["20261206_001_app".to_string()]
    );
    assert!(
        migrator
            .applied_migrations(&backend)
            .await
            .expect("applied")
            .is_empty()
    );
    migrator
        .verify_applied_checksums(&backend)
        .await
        .expect("verify");

    let exists = backend
        .query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'rume_migrations'",
        )
        .await
        .expect("count")
        .expect("row");
    assert_eq!(exists, "0", "read-only inspection must not run ledger DDL");
}

#[test]
#[should_panic(expected = "duplicate migration id")]
fn duplicate_migration_ids_are_rejected_at_registration() {
    let _ = Migrator::new()
        .add_migration(Migration::from_sql("001_same", "first", "SELECT 1;"))
        .add_migration(Migration::from_sql("001_same", "second", "SELECT 2;"));
}

#[test]
fn non_transactional_migration_flag_is_opt_in() {
    let normal = Migration::from_sql("001", "normal", "SELECT 1;");
    assert!(!normal.non_transactional);
    assert!(normal.non_transactional().non_transactional);
}

#[test]
fn clock_fallback_uses_the_injected_clock() {
    let clock = rume_foundation::time::TestClock::frozen_at(
        chrono::DateTime::from_timestamp(1_234, 0).expect("instant"),
    );
    let err = Err(PersistenceError::QueryFailed("no db clock".into()));
    assert_eq!(
        super::preflight::parse_clock_or_now(err, &clock),
        1_234,
        "the ledger fallback must read the injected clock"
    );
}
