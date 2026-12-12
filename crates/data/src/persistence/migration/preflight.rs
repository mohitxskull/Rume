//! Preflight and apply machinery for the migration runner: per-dialect SQL constants,
//! rollback-target selection, and the applied-order schema handling shared by every
//! backend.

use super::runner::{
    Migration, RUME_AUDIT_MIGRATION_ID, RUME_AUTH_MIGRATION_ID,
    RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID, RUME_CORE_MIGRATION_ID,
};
use crate::persistence::backend::{DatabaseBackend, DatabaseTransaction};
use crate::persistence::builder::SqlDialect;
use crate::persistence::dialect::DialectAssets;
use crate::persistence::error::PersistenceError;

#[cfg(feature = "mysql")]
use super::runner::{mysql_conn_execute_raw, mysql_conn_query_scalar_params};

pub(super) const PG_OUTBOX: &str = include_str!("../../../sql/postgres/outbox_schema.sql");
pub(super) const PG_JOBS: &str = include_str!("../../../sql/postgres/jobs_schema.sql");
pub(super) const PG_LOCKS: &str = include_str!("../../../sql/postgres/locks_schema.sql");
pub(super) const PG_LEADER: &str = include_str!("../../../sql/postgres/leader_schema.sql");
pub(super) const PG_AUDIT: &str = include_str!("../../../sql/postgres/audit_schema.sql");
pub(super) const PG_CORE_DOWN: &str = include_str!("../../../sql/postgres/core_down.sql");

pub(super) const MYSQL_OUTBOX: &str = include_str!("../../../sql/mysql/outbox_schema.sql");
pub(super) const MYSQL_AUDIT: &str = include_str!("../../../sql/mysql/audit_schema.sql");
pub(super) const MYSQL_CORE_DOWN: &str = include_str!("../../../sql/mysql/core_down.sql");

pub(super) const SQLITE_OUTBOX: &str = include_str!("../../../sql/sqlite/outbox_schema.sql");
pub(super) const SQLITE_AUDIT: &str = include_str!("../../../sql/sqlite/audit_schema.sql");
pub(super) const SQLITE_CORE_DOWN: &str = include_str!("../../../sql/sqlite/core_down.sql");

pub(super) const PG_AUTH_SCHEMA: &str = include_str!("../../../sql/postgres/auth_schema.sql");
pub(super) const PG_AUTH_DOWN: &str = include_str!("../../../sql/postgres/auth_down.sql");
pub(super) const MYSQL_AUTH_SCHEMA: &str = include_str!("../../../sql/mysql/auth_schema.sql");
pub(super) const MYSQL_AUTH_DOWN: &str = include_str!("../../../sql/mysql/auth_down.sql");
pub(super) const SQLITE_AUTH_SCHEMA: &str = include_str!("../../../sql/sqlite/auth_schema.sql");
pub(super) const SQLITE_AUTH_DOWN: &str = include_str!("../../../sql/sqlite/auth_down.sql");

pub(super) const PG_AUTH_SESSION_ABSOLUTE_EXPIRY: &str =
    include_str!("../../../sql/postgres/auth_session_absolute_expiry.sql");
pub(super) const PG_AUTH_SESSION_ABSOLUTE_EXPIRY_DOWN: &str =
    include_str!("../../../sql/postgres/auth_session_absolute_expiry_down.sql");
pub(super) const MYSQL_AUTH_SESSION_ABSOLUTE_EXPIRY: &str =
    include_str!("../../../sql/mysql/auth_session_absolute_expiry.sql");
pub(super) const MYSQL_AUTH_SESSION_ABSOLUTE_EXPIRY_DOWN: &str =
    include_str!("../../../sql/mysql/auth_session_absolute_expiry_down.sql");
pub(super) const SQLITE_AUTH_SESSION_ABSOLUTE_EXPIRY: &str =
    include_str!("../../../sql/sqlite/auth_session_absolute_expiry.sql");
pub(super) const SQLITE_AUTH_SESSION_ABSOLUTE_EXPIRY_DOWN: &str =
    include_str!("../../../sql/sqlite/auth_session_absolute_expiry_down.sql");

pub(super) const PG_MIGRATIONS_SCHEMA: &str =
    include_str!("../../../sql/postgres/migrations_schema.sql");
pub(super) const MYSQL_MIGRATIONS_SCHEMA: &str =
    include_str!("../../../sql/mysql/migrations_schema.sql");
pub(super) const SQLITE_MIGRATIONS_SCHEMA: &str =
    include_str!("../../../sql/sqlite/migrations_schema.sql");

pub(super) const PG_MIGRATION_LEDGER_EXISTS: &str =
    include_str!("../../../sql/postgres/migration_ledger_exists.sql");
pub(super) const MYSQL_MIGRATION_LEDGER_EXISTS: &str =
    include_str!("../../../sql/mysql/migration_ledger_exists.sql");
pub(super) const SQLITE_MIGRATION_LEDGER_EXISTS: &str =
    include_str!("../../../sql/sqlite/migration_ledger_exists.sql");

/// Returns a read-only query that reports whether the migration ledger table exists.
pub(super) fn migration_ledger_exists_query(dialect: SqlDialect) -> &'static str {
    MIGRATION_LEDGER_SQL.for_dialect(dialect).ledger_exists
}

/// Canonical DDL for the migration tracking ledger table across all database backends.
pub const CREATE_MIGRATIONS_TABLE_DDL: &str = PG_MIGRATIONS_SCHEMA;

/// Returns the dialect-specific DDL for creating the `rume_migrations` table.
pub fn migrations_schema_ddl(dialect: SqlDialect) -> &'static str {
    MIGRATION_LEDGER_SQL.for_dialect(dialect).schema
}

// Per-dialect migration query SQL, externalized from inline string literals.
pub(super) const PG_MIGRATION_FIND_CHECKSUM: &str =
    include_str!("../../../sql/postgres/migration_find_checksum.sql");
pub(super) const PG_MIGRATION_INSERT: &str =
    include_str!("../../../sql/postgres/migration_insert.sql");
pub(super) const PG_MIGRATION_DELETE: &str =
    include_str!("../../../sql/postgres/migration_delete.sql");
pub(super) const PG_MIGRATION_LIST_APPLIED: &str =
    include_str!("../../../sql/common/migration_list_applied.sql");
pub(super) const PG_ADVISORY_LOCK: &str =
    include_str!("../../../sql/postgres/pg_advisory_lock.sql");
pub(super) const PG_CLOCK: &str = include_str!("../../../sql/postgres/pg_clock.sql");

pub(super) const MYSQL_MIGRATION_FIND_CHECKSUM: &str =
    include_str!("../../../sql/mysql/migration_find_checksum.sql");
pub(super) const MYSQL_MIGRATION_INSERT: &str =
    include_str!("../../../sql/mysql/migration_insert.sql");
pub(super) const MYSQL_MIGRATION_DELETE: &str =
    include_str!("../../../sql/mysql/migration_delete.sql");
#[cfg(any(feature = "mysql", test))]
pub(super) const MYSQL_CLOCK: &str = include_str!("../../../sql/mysql/mysql_clock.sql");
#[cfg(feature = "mysql")]
pub(super) const MYSQL_MIGRATION_LOCK: &str =
    include_str!("../../../sql/mysql/mysql_migration_lock.sql");
#[cfg(feature = "mysql")]
pub(super) const MYSQL_MIGRATION_UNLOCK: &str =
    include_str!("../../../sql/mysql/mysql_migration_unlock.sql");

pub(super) const SQLITE_MIGRATION_FIND_CHECKSUM: &str =
    include_str!("../../../sql/sqlite/migration_find_checksum.sql");
pub(super) const SQLITE_MIGRATION_INSERT: &str =
    include_str!("../../../sql/sqlite/migration_insert.sql");
pub(super) const SQLITE_MIGRATION_DELETE: &str =
    include_str!("../../../sql/sqlite/migration_delete.sql");
pub(super) const SQLITE_CLOCK: &str = include_str!("../../../sql/sqlite/sqlite_clock.sql");
pub(super) const SQLITE_BUSY_TIMEOUT: &str =
    include_str!("../../../sql/sqlite/sqlite_busy_timeout.sql");

/// Migration-ledger statements, one set per dialect.
#[derive(Clone, Copy)]
struct MigrationLedgerSql {
    ledger_exists: &'static str,
    schema: &'static str,
    find_checksum: &'static str,
    insert: &'static str,
    delete: &'static str,
}

static MIGRATION_LEDGER_SQL: DialectAssets<MigrationLedgerSql> = DialectAssets::new(
    MigrationLedgerSql {
        ledger_exists: PG_MIGRATION_LEDGER_EXISTS,
        schema: PG_MIGRATIONS_SCHEMA,
        find_checksum: PG_MIGRATION_FIND_CHECKSUM,
        insert: PG_MIGRATION_INSERT,
        delete: PG_MIGRATION_DELETE,
    },
    MigrationLedgerSql {
        ledger_exists: MYSQL_MIGRATION_LEDGER_EXISTS,
        schema: MYSQL_MIGRATIONS_SCHEMA,
        find_checksum: MYSQL_MIGRATION_FIND_CHECKSUM,
        insert: MYSQL_MIGRATION_INSERT,
        delete: MYSQL_MIGRATION_DELETE,
    },
    MigrationLedgerSql {
        ledger_exists: SQLITE_MIGRATION_LEDGER_EXISTS,
        schema: SQLITE_MIGRATIONS_SCHEMA,
        find_checksum: SQLITE_MIGRATION_FIND_CHECKSUM,
        insert: SQLITE_MIGRATION_INSERT,
        delete: SQLITE_MIGRATION_DELETE,
    },
);

pub(super) fn find_checksum_query(dialect: SqlDialect) -> &'static str {
    MIGRATION_LEDGER_SQL.for_dialect(dialect).find_checksum
}

pub(super) fn insert_migration_query(dialect: SqlDialect) -> &'static str {
    MIGRATION_LEDGER_SQL.for_dialect(dialect).insert
}

pub(super) fn delete_migration_query(dialect: SqlDialect) -> &'static str {
    MIGRATION_LEDGER_SQL.for_dialect(dialect).delete
}

/// One migration SQL asset: a single static statement, or the Postgres core
/// schema composed from its outbox, jobs, locks, and leader fragments.
#[derive(Clone, Copy)]
enum MigrationAsset {
    Static(&'static str),
    PostgresCoreUp,
}

impl MigrationAsset {
    fn render(self) -> String {
        match self {
            MigrationAsset::Static(sql) => sql.to_string(),
            MigrationAsset::PostgresCoreUp => {
                format!("{}\n{}\n{}\n{}", PG_OUTBOX, PG_JOBS, PG_LOCKS, PG_LEADER)
            }
        }
    }
}

/// Up/down assets for the core, audit, auth, and absolute-expiry migrations, one set per dialect.
#[derive(Clone, Copy)]
struct MigrationAssets {
    core_up: MigrationAsset,
    core_down: &'static str,
    audit_up: &'static str,
    auth_up: &'static str,
    auth_down: &'static str,
    auth_absolute_up: &'static str,
    auth_absolute_down: &'static str,
}

static MIGRATION_ASSETS: DialectAssets<MigrationAssets> = DialectAssets::new(
    MigrationAssets {
        core_up: MigrationAsset::PostgresCoreUp,
        core_down: PG_CORE_DOWN,
        audit_up: PG_AUDIT,
        auth_up: PG_AUTH_SCHEMA,
        auth_down: PG_AUTH_DOWN,
        auth_absolute_up: PG_AUTH_SESSION_ABSOLUTE_EXPIRY,
        auth_absolute_down: PG_AUTH_SESSION_ABSOLUTE_EXPIRY_DOWN,
    },
    MigrationAssets {
        core_up: MigrationAsset::Static(MYSQL_OUTBOX),
        core_down: MYSQL_CORE_DOWN,
        audit_up: MYSQL_AUDIT,
        auth_up: MYSQL_AUTH_SCHEMA,
        auth_down: MYSQL_AUTH_DOWN,
        auth_absolute_up: MYSQL_AUTH_SESSION_ABSOLUTE_EXPIRY,
        auth_absolute_down: MYSQL_AUTH_SESSION_ABSOLUTE_EXPIRY_DOWN,
    },
    MigrationAssets {
        core_up: MigrationAsset::Static(SQLITE_OUTBOX),
        core_down: SQLITE_CORE_DOWN,
        audit_up: SQLITE_AUDIT,
        auth_up: SQLITE_AUTH_SCHEMA,
        auth_down: SQLITE_AUTH_DOWN,
        auth_absolute_up: SQLITE_AUTH_SESSION_ABSOLUTE_EXPIRY,
        auth_absolute_down: SQLITE_AUTH_SESSION_ABSOLUTE_EXPIRY_DOWN,
    },
);

/// Returns the legacy core persistence migration (outbox, jobs, locks, leader) for `dialect`.
///
/// Why: `20261104_001_rume_core_schemas` is already applied in deployed databases and its
/// checksum is pinned by tests, so it stays byte-for-byte immutable. New subsystems are
/// registered as their own append-only migrations instead of extending this one.
pub fn core_migrations(dialect: SqlDialect) -> Vec<Migration> {
    let assets = MIGRATION_ASSETS.for_dialect(dialect);
    vec![
        Migration::from_sql(
            RUME_CORE_MIGRATION_ID,
            "Initialize Rume core persistence tables",
            assets.core_up.render(),
        )
        .with_down(assets.core_down),
    ]
}

/// Returns the audit-log migrations for `dialect`.
///
/// The audit table is intentionally irreversible: rolling back never drops
/// pre-existing audit history.
pub fn audit_migrations(dialect: SqlDialect) -> Vec<Migration> {
    let up_sql = MIGRATION_ASSETS.for_dialect(dialect).audit_up;
    vec![Migration::from_sql(
        RUME_AUDIT_MIGRATION_ID,
        "Initialize Rume audit log table",
        up_sql,
    )]
}

/// Returns the auth, session, API-key, RBAC, and multi-tenancy migrations for `dialect`.
///
/// These tables share one append-only migration because the original
/// `20261126_001_rume_auth_schemas` migration is already applied in deployed
/// databases and must not be rewritten.
pub fn auth_migrations(dialect: SqlDialect) -> Vec<Migration> {
    let assets = MIGRATION_ASSETS.for_dialect(dialect);
    let (up_sql, down_sql) = (assets.auth_up, assets.auth_down);
    // Why a second migration: the original auth migration is already applied in
    // deployed databases and must never be rewritten; the absolute session
    // deadline column is added on top of it.
    let (absolute_up, absolute_down) = (assets.auth_absolute_up, assets.auth_absolute_down);
    vec![
        Migration::from_sql(
            RUME_AUTH_MIGRATION_ID,
            "Initialize Rume auth and multi-tenancy tables",
            up_sql,
        )
        .with_down(down_sql),
        Migration::from_sql(
            RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID,
            "Add absolute expiry to Rume sessions",
            absolute_up,
        )
        .with_down(absolute_down),
    ]
}

pub(super) const LIST_APPLIED_MIGRATIONS_SQL: &str = PG_MIGRATION_LIST_APPLIED;
pub(super) const NEXT_APPLIED_ORDER_SQL: &str =
    include_str!("../../../sql/common/migration_next_applied_order.sql");
pub(super) const APPLIED_ORDER_MYSQL_COUNT_SQL: &str =
    include_str!("../../../sql/mysql/migration_applied_order_count.sql");
pub(super) const APPLIED_ORDER_SQLITE_COUNT_SQL: &str =
    include_str!("../../../sql/sqlite/migration_applied_order_count.sql");
pub(super) const LIST_APPLIED_ORDER_SQL: &str =
    include_str!("../../../sql/common/migration_list_applied_order.sql");

// Applied-order column maintenance SQL, externalized from inline string literals.
pub(super) const PG_ADD_APPLIED_ORDER_SQL: &str =
    include_str!("../../../sql/postgres/migration_add_applied_order.sql");
pub(super) const SQLITE_ADD_APPLIED_ORDER_SQL: &str =
    include_str!("../../../sql/sqlite/migration_add_applied_order.sql");
pub(super) const ADD_APPLIED_ORDER_SQL: &str =
    include_str!("../../../sql/common/migration_add_applied_order.sql");

// Transaction-control SQL used by the MySQL migration paths.
#[cfg(feature = "mysql")]
pub(super) const MYSQL_START_TRANSACTION: &str =
    include_str!("../../../sql/mysql/start_transaction.sql");
#[cfg(feature = "mysql")]
pub(super) const COMMIT_SQL: &str = include_str!("../../../sql/common/commit.sql");
#[cfg(feature = "mysql")]
pub(super) const ROLLBACK_SQL: &str = include_str!("../../../sql/common/rollback.sql");

pub(super) fn select_rollback_target<'a>(
    migrations: &'a [Migration],
    applied_rows: &[(String, i64, i64)],
) -> Option<&'a Migration> {
    let mut best: Option<(i64, i64, usize, &'a Migration)> = None;
    for (id, applied_order, applied_at) in applied_rows {
        if let Some((registry_idx, migration)) =
            migrations.iter().enumerate().find(|(_, m)| m.id == *id)
        {
            let key = (*applied_order, *applied_at, registry_idx);
            let replace = match best {
                None => true,
                Some((bo, ba, bi, _)) => key > (bo, ba, bi),
            };
            if replace {
                best = Some((*applied_order, *applied_at, registry_idx, migration));
            }
        }
    }
    best.map(|(_, _, _, m)| m)
}

pub(super) async fn ensure_applied_order_column_tx<T: DatabaseTransaction>(
    tx: &T,
    dialect: SqlDialect,
) -> Result<(), PersistenceError> {
    match dialect {
        SqlDialect::Postgres => {
            tx.execute(PG_ADD_APPLIED_ORDER_SQL).await?;
        }
        SqlDialect::Sqlite => {
            let count = tx.query_scalar(APPLIED_ORDER_SQLITE_COUNT_SQL).await?;
            if count.as_deref() == Some("0") {
                let alter = tx.execute(SQLITE_ADD_APPLIED_ORDER_SQL).await;
                if let Err(err) = alter {
                    // Why: tolerate a concurrent ADD COLUMN only after re-verifying the column.
                    let recount = tx.query_scalar(APPLIED_ORDER_SQLITE_COUNT_SQL).await?;
                    if recount.as_deref() == Some("0") {
                        return Err(err);
                    }
                }
            }
        }
        SqlDialect::MySql => {
            // Why: `ensure_applied_order_column_tx` is only invoked from the `Postgres` and
            // `Sqlite` transactional paths; MySQL performs the same check on a pinned
            // connection via `ensure_applied_order_column_mysql`.
        }
    }
    Ok(())
}

pub(super) async fn ensure_applied_order_column_backend<B: DatabaseBackend>(
    backend: &B,
) -> Result<(), PersistenceError> {
    match backend.dialect() {
        SqlDialect::Postgres => {
            backend.execute(PG_ADD_APPLIED_ORDER_SQL).await?;
        }
        SqlDialect::Sqlite => {
            let count = backend.query_scalar(APPLIED_ORDER_SQLITE_COUNT_SQL).await?;
            if count.as_deref() == Some("0") {
                let alter = backend.execute(SQLITE_ADD_APPLIED_ORDER_SQL).await;
                if let Err(err) = alter {
                    // Why: `applied_migrations` runs outside the migration lock, so a concurrent
                    // migrator may add the column first; tolerate only after re-verifying it.
                    let recount = backend.query_scalar(APPLIED_ORDER_SQLITE_COUNT_SQL).await?;
                    if recount.as_deref() == Some("0") {
                        return Err(err);
                    }
                }
            }
        }
        SqlDialect::MySql => {
            let count = backend.query_scalar(APPLIED_ORDER_MYSQL_COUNT_SQL).await?;
            if count.as_deref() == Some("0") {
                let alter = backend.execute(ADD_APPLIED_ORDER_SQL).await;
                if let Err(err) = alter {
                    // Why: `applied_migrations` runs outside the named lock, so a concurrent
                    // migrator may add the column first (duplicate-column error); tolerate only
                    // after re-verifying the column exists.
                    let recount = backend.query_scalar(APPLIED_ORDER_MYSQL_COUNT_SQL).await?;
                    if recount.as_deref() == Some("0") {
                        return Err(err);
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn next_applied_order_tx<T: DatabaseTransaction>(
    tx: &T,
) -> Result<i64, PersistenceError> {
    let raw = tx.query_scalar(NEXT_APPLIED_ORDER_SQL).await?;
    Ok(raw
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(1))
}

pub(super) async fn fetch_applied_order_rows_tx<T: DatabaseTransaction>(
    tx: &T,
) -> Result<Vec<(String, i64, i64)>, PersistenceError> {
    let rows = tx.fetch_all(LIST_APPLIED_ORDER_SQL, &[]).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.get("id")?;
        let applied_order: i64 = row.get("applied_order")?;
        let applied_at: i64 = row.get("applied_at")?;
        out.push((id, applied_order, applied_at));
    }
    Ok(out)
}

#[cfg(feature = "mysql")]
pub(super) async fn ensure_applied_order_column_mysql(
    conn: &mut sqlx::MySqlConnection,
) -> Result<(), PersistenceError> {
    let count = mysql_conn_query_scalar_params(conn, APPLIED_ORDER_MYSQL_COUNT_SQL, &[]).await?;
    if count.as_deref() == Some("0") {
        let alter = mysql_conn_execute_raw(conn, ADD_APPLIED_ORDER_SQL).await;
        if let Err(err) = alter {
            // Why: a concurrent migrator may have added the column between the check and the
            // ALTER; tolerate the duplicate-column failure only after re-verifying the column.
            let recount =
                mysql_conn_query_scalar_params(conn, APPLIED_ORDER_MYSQL_COUNT_SQL, &[]).await?;
            if recount.as_deref() == Some("0") {
                return Err(err);
            }
        }
    }
    Ok(())
}

#[cfg(feature = "mysql")]
pub(super) async fn next_applied_order_mysql(
    conn: &mut sqlx::MySqlConnection,
) -> Result<i64, PersistenceError> {
    let raw = mysql_conn_query_scalar_params(conn, NEXT_APPLIED_ORDER_SQL, &[]).await?;
    Ok(raw
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(1))
}

#[cfg(feature = "mysql")]
pub(super) async fn fetch_applied_order_rows_mysql(
    conn: &mut sqlx::MySqlConnection,
) -> Result<Vec<(String, i64, i64)>, PersistenceError> {
    use sqlx::Row;
    let rows = sqlx::query(LIST_APPLIED_ORDER_SQL)
        .fetch_all(conn)
        .await
        .map_err(crate::persistence::backend::map_sqlx_error)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row
            .try_get("id")
            .map_err(|e| PersistenceError::DecodeError {
                column: "id".into(),
                message: e.to_string(),
            })?;
        let applied_order: i64 =
            row.try_get("applied_order")
                .map_err(|e| PersistenceError::DecodeError {
                    column: "applied_order".into(),
                    message: e.to_string(),
                })?;
        let applied_at: i64 = row
            .try_get::<i64, _>("applied_at")
            .or_else(|_| row.try_get::<u64, _>("applied_at").map(|v| v as i64))
            .map_err(|e| PersistenceError::DecodeError {
                column: "applied_at".into(),
                message: e.to_string(),
            })?;
        out.push((id, applied_order, applied_at));
    }
    Ok(out)
}

pub(super) fn parse_clock_or_now(
    clock_res: Result<Option<String>, PersistenceError>,
    clock: &dyn rume_foundation::time::Clock,
) -> i64 {
    let now = if let Ok(Some(s)) = clock_res
        && let Ok(ts) = s.parse::<u64>()
    {
        ts
    } else {
        clock.now().timestamp().max(0) as u64
    };
    now as i64
}
