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
    assert_eq!(summary.applied, vec![RUME_AUTH_MIGRATION_ID.to_string()]);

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

    // Rollback drops all 6 tables cleanly.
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
    assert_eq!(combined.migrations().len(), 3);
    assert_eq!(combined.migrations()[0].id, RUME_CORE_MIGRATION_ID);
    assert_eq!(combined.migrations()[1].id, RUME_AUDIT_MIGRATION_ID);
    assert_eq!(combined.migrations()[2].id, RUME_AUTH_MIGRATION_ID);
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
