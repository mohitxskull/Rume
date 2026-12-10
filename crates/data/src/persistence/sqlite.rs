//! Embedded SQLite database backend integration using SQLx.

use std::fmt::Debug;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{AssertSqlSafe, Row, SqlitePool};

use crate::persistence::backend::{
    BoxFuture, DatabaseBackend, DatabaseTransaction, DbValue, map_sqlx_error,
};
use crate::persistence::config::DatabaseConfig;
use crate::persistence::error::PersistenceError;
use crate::persistence::row::DbRow;

const OUTBOX_SCHEMA: &str = include_str!("../../sql/sqlite/outbox_schema.sql");
const MIGRATIONS_SCHEMA: &str = include_str!("../../sql/sqlite/migrations_schema.sql");

// Per-operation SQLite SQL, externalized from inline string literals.
const SQLITE_PING_SQL: &str = include_str!("../../sql/common/ping.sql");
const SQLITE_AUDIT_INSERT_SQL: &str = include_str!("../../sql/sqlite/audit_insert.sql");
const SQLITE_BUSY_TIMEOUT_RESET: &str =
    include_str!("../../sql/sqlite/sqlite_busy_timeout_5000.sql");
const SQLITE_BUSY_TIMEOUT_MIGRATION: &str =
    include_str!("../../sql/sqlite/sqlite_busy_timeout_60000.sql");
const SQLITE_BEGIN_IMMEDIATE: &str = include_str!("../../sql/sqlite/sqlite_begin_immediate.sql");

/// Embedded SQLite database backend backed by an asynchronous SQLx connection pool.
#[derive(Clone)]
pub struct SqliteBackend {
    pool: SqlitePool,
    /// Whether to reset `busy_timeout` on every acquired connection.
    ///
    /// A caller-owned pool cannot be given an `after_release` hook after it was built, so
    /// `from_pool` cleans each connection on acquire instead: a connection leaked at
    /// `busy_timeout = 60000` by a cancelled `begin_immediate_transaction` is restored to
    /// the 5000ms default before its next use.
    reset_busy_timeout_on_acquire: bool,
}

impl Debug for SqliteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteBackend")
            .field("size", &self.pool.size())
            .finish()
    }
}

/// A SQLite statement whose placeholder arity was validated on construction.
///
/// The backend's query methods only accept this type, so a new call site
/// cannot reach the driver without the placeholder check.
#[derive(Debug, Clone, Copy)]
struct ValidatedSqliteStatement<'a>(&'a str);

impl<'a> ValidatedSqliteStatement<'a> {
    fn new(sql: &'a str, param_count: usize) -> Result<Self, PersistenceError> {
        validate_sqlite_placeholders(sql, param_count)?;
        Ok(Self(sql))
    }

    fn as_str(self) -> &'a str {
        self.0
    }
}

impl SqliteBackend {
    /// Creates a new in-memory SQLite backend.
    pub async fn in_memory() -> Result<Self, PersistenceError> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|e| PersistenceError::ConnectionFailed(e.to_string()))?
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_millis(5000));

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            // Why: reset `PRAGMA busy_timeout = 5000` on every connection release so even a
            // cancelled or panicked `begin_immediate_transaction` never leaks `busy_timeout = 60000`
            // back into the pool.
            .after_release(|conn, _meta| {
                Box::pin(async move {
                    sqlx::query(SQLITE_BUSY_TIMEOUT_RESET).execute(conn).await?;
                    Ok(true)
                })
            })
            .connect_with(opts)
            .await
            .map_err(|e| PersistenceError::ConnectionFailed(e.to_string()))?;

        Ok(Self {
            pool,
            reset_busy_timeout_on_acquire: false,
        })
    }

    /// Opens an SQLite database at the given file path.
    pub async fn open(path: &str) -> Result<Self, PersistenceError> {
        let config = DatabaseConfig::new(path);
        Self::new(&config).await
    }

    /// Creates an SQLite backend from a [`DatabaseConfig`].
    pub async fn new(config: &DatabaseConfig) -> Result<Self, PersistenceError> {
        let url = config.url.trim();
        if url == "sqlite::memory:" || url == ":memory:" || url == "memory://" || url.is_empty() {
            Self::in_memory().await
        } else {
            let path_url = if url.starts_with("sqlite://") || url.starts_with("sqlite:") {
                url.to_string()
            } else {
                format!("sqlite://{url}")
            };
            let opts = SqliteConnectOptions::from_str(&path_url)
                .map_err(|e| PersistenceError::ConnectionFailed(e.to_string()))?
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .foreign_keys(true)
                .busy_timeout(Duration::from_millis(5000));

            let mut pool_opts = SqlitePoolOptions::new()
                .max_connections(config.max_connections.max(1))
                .min_connections(config.min_connections)
                .acquire_timeout(config.connect_timeout())
                // Why: reset `PRAGMA busy_timeout = 5000` on every connection release so even a
                // cancelled or panicked `begin_immediate_transaction` never leaks
                // `busy_timeout = 60000` back into the pool.
                .after_release(|conn, _meta| {
                    Box::pin(async move {
                        sqlx::query(SQLITE_BUSY_TIMEOUT_RESET).execute(conn).await?;
                        Ok(true)
                    })
                });
            if let Some(idle) = config.idle_timeout() {
                pool_opts = pool_opts.idle_timeout(idle);
            }

            let pool = pool_opts
                .connect_with(opts)
                .await
                .map_err(|e| PersistenceError::ConnectionFailed(e.to_string()))?;

            Ok(Self {
                pool,
                reset_busy_timeout_on_acquire: false,
            })
        }
    }

    /// Creates a backend directly from an existing `SqlitePool`.
    ///
    /// Because the pool is already built, an `after_release` hook cannot be attached; the
    /// backend instead resets `PRAGMA busy_timeout = 5000` on every connection it acquires.
    pub fn from_pool(pool: SqlitePool) -> Self {
        Self {
            pool,
            reset_busy_timeout_on_acquire: true,
        }
    }

    /// Acquires a pooled connection, restoring the default `busy_timeout` when needed.
    async fn acquire(&self) -> Result<sqlx::pool::PoolConnection<sqlx::Sqlite>, PersistenceError> {
        let mut conn = self.pool.acquire().await.map_err(map_sqlx_error)?;
        if self.reset_busy_timeout_on_acquire {
            sqlx::query(SQLITE_BUSY_TIMEOUT_RESET)
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
        }
        Ok(conn)
    }

    /// Returns a reference to the underlying `SqlitePool`.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Initializes the `rume_outbox` table if it does not already exist.
    pub async fn init_outbox_table(&self) -> Result<(), PersistenceError> {
        self.execute(OUTBOX_SCHEMA).await?;
        Ok(())
    }

    /// Initializes the `rume_migrations` table if it does not already exist.
    pub async fn init_migrations_table(&self) -> Result<(), PersistenceError> {
        self.execute(MIGRATIONS_SCHEMA).await?;
        Ok(())
    }
}

fn bind_sqlite_params<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    params: &'q [DbValue],
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    for param in params {
        query = match param {
            DbValue::Null => query.bind(None as Option<String>),
            DbValue::Text(s) => query.bind(s.as_str()),
            DbValue::Int(i) => query.bind(*i),
            DbValue::Float(f) => query.bind(*f),
            DbValue::Bool(b) => query.bind(*b),
            DbValue::Bytes(b) => query.bind(b.as_slice()),
        };
    }
    query
}

fn extract_sqlite_scalar(row: &SqliteRow) -> Result<Option<String>, PersistenceError> {
    // Why: SQLite's String decoder maps NULL to "", so NULL must be detected
    // before any type attempt or it would masquerade as an empty string.
    if sqlx::ValueRef::is_null(&row.try_get_raw(0).map_err(map_sqlx_error)?) {
        return Ok(None);
    }
    if let Ok(val) = row.try_get::<String, _>(0) {
        return Ok(Some(val));
    }
    if let Ok(val) = row.try_get::<i64, _>(0) {
        return Ok(Some(val.to_string()));
    }
    if let Ok(val) = row.try_get::<i32, _>(0) {
        return Ok(Some(val.to_string()));
    }
    if let Ok(val) = row.try_get::<f64, _>(0) {
        return Ok(Some(val.to_string()));
    }
    if let Ok(val) = row.try_get::<bool, _>(0) {
        return Ok(Some(val.to_string()));
    }
    Err(PersistenceError::DecodeError {
        column: "0".to_string(),
        message: "unsupported column type for query_scalar".to_string(),
    })
}

impl DatabaseBackend for SqliteBackend {
    type Transaction = SqliteTransaction;

    fn ping(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async move {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                let mut conn = self.acquire().await?;
                sqlx::query(SQLITE_PING_SQL)
                    .execute(&mut *conn)
                    .await
                    .map_err(map_sqlx_error)
            })
            .await
            .map_err(|_| PersistenceError::Timeout)?
            .map(|_| ())
        })
    }

    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        let statement = statement.to_string();
        let params_vec = params.to_vec();
        Box::pin(async move {
            let statement = ValidatedSqliteStatement::new(&statement, params_vec.len())?;
            let mut conn = self.acquire().await?;
            if params_vec.is_empty() {
                let res = sqlx::raw_sql(AssertSqlSafe(statement.as_str()))
                    .execute(&mut *conn)
                    .await
                    .map_err(map_sqlx_error)?;
                Ok(res.rows_affected())
            } else {
                let query =
                    bind_sqlite_params(sqlx::query(AssertSqlSafe(statement.as_str())), &params_vec);
                let res = query.execute(&mut *conn).await.map_err(map_sqlx_error)?;
                Ok(res.rows_affected())
            }
        })
    }

    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        let query = query.trim().to_string();
        let params_vec = params.to_vec();
        Box::pin(async move {
            let query = ValidatedSqliteStatement::new(&query, params_vec.len())?;
            let mut conn = self.acquire().await?;
            let query_obj =
                bind_sqlite_params(sqlx::query(AssertSqlSafe(query.as_str())), &params_vec);
            let row: Option<SqliteRow> = query_obj
                .fetch_optional(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;

            row.map(|r| extract_sqlite_scalar(&r)).unwrap_or(Ok(None))
        })
    }

    fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        let statement = statement.to_string();
        let params_vec = params.to_vec();
        Box::pin(async move {
            let statement = ValidatedSqliteStatement::new(&statement, params_vec.len())?;
            let mut conn = self.acquire().await?;
            let query =
                bind_sqlite_params(sqlx::query(AssertSqlSafe(statement.as_str())), &params_vec);
            let rows: Vec<SqliteRow> = query.fetch_all(&mut *conn).await.map_err(map_sqlx_error)?;
            rows.iter().map(sqlx_sqlite_row_to_db_row).collect()
        })
    }

    fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        let statement = statement.to_string();
        let params_vec = params.to_vec();
        Box::pin(async move {
            let statement = ValidatedSqliteStatement::new(&statement, params_vec.len())?;
            let mut conn = self.acquire().await?;
            let query =
                bind_sqlite_params(sqlx::query(AssertSqlSafe(statement.as_str())), &params_vec);
            let row: Option<SqliteRow> = query
                .fetch_optional(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
            row.as_ref().map(sqlx_sqlite_row_to_db_row).transpose()
        })
    }

    fn record_audit_log(
        &self,
        id: &str,
        action: &str,
        resource: &str,
        status: &str,
        actor_id: Option<&str>,
        target_id: Option<&str>,
        ip_address: Option<&str>,
        metadata: &str,
        created_at: i64,
    ) -> BoxFuture<'_, Result<(), PersistenceError>> {
        let id = id.to_string();
        let action = action.to_string();
        let resource = resource.to_string();
        let status = status.to_string();
        let actor_id = actor_id.map(|s| s.to_string());
        let target_id = target_id.map(|s| s.to_string());
        let ip_address = ip_address.map(|s| s.to_string());
        let metadata = metadata.to_string();
        Box::pin(async move {
            let mut conn = self.acquire().await?;
            sqlx::query(SQLITE_AUDIT_INSERT_SQL)
                .bind(id)
                .bind(action)
                .bind(resource)
                .bind(status)
                .bind(actor_id)
                .bind(target_id)
                .bind(ip_address)
                .bind(metadata)
                .bind(created_at)
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
            Ok(())
        })
    }

    fn begin_transaction(&self) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
        Box::pin(async move {
            let conn = self.acquire().await?;
            let tx = sqlx::Transaction::begin(conn, None)
                .await
                .map_err(map_sqlx_error)?;
            Ok(SqliteTransaction {
                tx: Arc::new(tokio::sync::Mutex::new(Some(tx))),
                restore_busy_timeout: false,
            })
        })
    }

    fn begin_immediate_transaction(
        &self,
    ) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
        Box::pin(async move {
            // Why: configure `PRAGMA busy_timeout = 60000` on the acquired connection
            // BEFORE `BEGIN IMMEDIATE` so the write-lock acquisition itself uses the
            // 60-second migration busy timeout instead of the pool's 5-second default.
            // Deferred `BEGIN` followed by a read and then a write fails immediately
            // with `SQLITE_BUSY_SNAPSHOT` regardless of `busy_timeout`; `BEGIN IMMEDIATE`
            // acquires the RESERVED write lock up front so `busy_timeout` serializes callers.
            let mut conn = self.acquire().await?;
            sqlx::query(SQLITE_BUSY_TIMEOUT_MIGRATION)
                .execute(&mut *conn)
                .await
                .map_err(map_sqlx_error)?;
            let tx = sqlx::Transaction::begin(
                conn,
                Some(sqlx::SqlStr::from_static(SQLITE_BEGIN_IMMEDIATE)),
            )
            .await
            .map_err(map_sqlx_error)?;
            Ok(SqliteTransaction {
                tx: Arc::new(tokio::sync::Mutex::new(Some(tx))),
                restore_busy_timeout: true,
            })
        })
    }

    fn pool_size(&self) -> u32 {
        self.pool.size()
    }

    fn pool_idle(&self) -> u32 {
        self.pool.num_idle() as u32
    }

    fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.pool.close().await;
        })
    }

    fn dialect(&self) -> rume_foundation::sql::SqlDialect {
        rume_foundation::sql::SqlDialect::Sqlite
    }
}

/// Active transaction handle for SQLite.
#[derive(Clone)]
pub struct SqliteTransaction {
    tx: Arc<tokio::sync::Mutex<Option<sqlx::Transaction<'static, sqlx::Sqlite>>>>,
    /// When `true`, restore `PRAGMA busy_timeout = 5000` before returning the connection
    /// to the pool so `begin_immediate_transaction` never leaves pooled connections stuck
    /// at 60000ms (`RC-42`).
    restore_busy_timeout: bool,
}

impl SqliteTransaction {
    /// Returns a reference to the shared mutex containing the native SQLx transaction.
    ///
    /// This escape hatch allows applications to execute driver-native SQLx queries directly
    /// while participating in the same transaction boundary.
    pub fn raw_tx(
        &self,
    ) -> &Arc<tokio::sync::Mutex<Option<sqlx::Transaction<'static, sqlx::Sqlite>>>> {
        &self.tx
    }
}

impl Debug for SqliteTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTransaction").finish()
    }
}

impl DatabaseTransaction for SqliteTransaction {
    fn dialect(&self) -> rume_foundation::sql::SqlDialect {
        rume_foundation::sql::SqlDialect::Sqlite
    }

    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        let statement = statement.to_string();
        let params_vec = params.to_vec();
        let tx_arc = Arc::clone(&self.tx);
        Box::pin(async move {
            let mut guard = tx_arc.lock().await;
            let tx = guard.as_mut().ok_or_else(|| {
                PersistenceError::TransactionError("transaction already resolved".into())
            })?;
            // Why: Match `SqliteBackend::execute_params` by routing empty-param
            // calls through `sqlx::raw_sql` for unprepared/multi-statement SQL
            // and mapping all sqlx errors via `map_sqlx_error` to preserve
            // driver error classification. Enforce `validate_managed_transaction_sql`
            // (matching `PostgresTransaction` and `MysqlTransaction`) so raw SQL
            // batches cannot resolve the managed transaction out-of-band, and reject
            // unbound SQLite placeholders first so `raw_sql` cannot silently bind them
            // as NULL.
            crate::persistence::backend::validate_managed_transaction_sql(
                &statement,
                &sqlparser::dialect::SQLiteDialect {},
            )?;
            let statement = ValidatedSqliteStatement::new(&statement, params_vec.len())?;
            let res = if params_vec.is_empty() {
                sqlx::raw_sql(AssertSqlSafe(statement.as_str()))
                    .execute(&mut **tx)
                    .await
                    .map_err(map_sqlx_error)?
            } else {
                let query =
                    bind_sqlite_params(sqlx::query(AssertSqlSafe(statement.as_str())), &params_vec);
                query.execute(&mut **tx).await.map_err(map_sqlx_error)?
            };
            Ok(res.rows_affected())
        })
    }

    fn execute(&self, statement: &str) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        self.execute_params(statement, &[])
    }

    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        let query = query.trim().to_string();
        let params_vec = params.to_vec();
        let tx_arc = Arc::clone(&self.tx);
        Box::pin(async move {
            let mut guard = tx_arc.lock().await;
            let tx = guard.as_mut().ok_or_else(|| {
                PersistenceError::TransactionError("transaction already resolved".into())
            })?;
            crate::persistence::backend::validate_managed_transaction_sql(
                &query,
                &sqlparser::dialect::SQLiteDialect {},
            )?;
            let query = ValidatedSqliteStatement::new(&query, params_vec.len())?;
            let query_obj =
                bind_sqlite_params(sqlx::query(AssertSqlSafe(query.as_str())), &params_vec);
            let row: Option<SqliteRow> = query_obj
                .fetch_optional(&mut **tx)
                .await
                .map_err(map_sqlx_error)?;
            row.map(|r| extract_sqlite_scalar(&r)).unwrap_or(Ok(None))
        })
    }

    fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        let statement = statement.to_string();
        let params_vec = params.to_vec();
        let tx_arc = Arc::clone(&self.tx);
        Box::pin(async move {
            let mut guard = tx_arc.lock().await;
            let tx = guard.as_mut().ok_or_else(|| {
                PersistenceError::TransactionError("transaction already resolved".into())
            })?;
            crate::persistence::backend::validate_managed_transaction_sql(
                &statement,
                &sqlparser::dialect::SQLiteDialect {},
            )?;
            let statement = ValidatedSqliteStatement::new(&statement, params_vec.len())?;
            let query =
                bind_sqlite_params(sqlx::query(AssertSqlSafe(statement.as_str())), &params_vec);
            let rows: Vec<SqliteRow> = query.fetch_all(&mut **tx).await.map_err(map_sqlx_error)?;
            rows.iter().map(sqlx_sqlite_row_to_db_row).collect()
        })
    }

    fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        let statement = statement.to_string();
        let params_vec = params.to_vec();
        let tx_arc = Arc::clone(&self.tx);
        Box::pin(async move {
            let mut guard = tx_arc.lock().await;
            let tx = guard.as_mut().ok_or_else(|| {
                PersistenceError::TransactionError("transaction already resolved".into())
            })?;
            crate::persistence::backend::validate_managed_transaction_sql(
                &statement,
                &sqlparser::dialect::SQLiteDialect {},
            )?;
            let statement = ValidatedSqliteStatement::new(&statement, params_vec.len())?;
            let query =
                bind_sqlite_params(sqlx::query(AssertSqlSafe(statement.as_str())), &params_vec);
            let row: Option<SqliteRow> = query
                .fetch_optional(&mut **tx)
                .await
                .map_err(map_sqlx_error)?;
            row.as_ref().map(sqlx_sqlite_row_to_db_row).transpose()
        })
    }

    fn query_scalar(&self, query: &str) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        self.query_scalar_params(query, &[])
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        let tx_arc = Arc::clone(&self.tx);
        let restore = self.restore_busy_timeout;
        Box::pin(async move {
            let mut guard = tx_arc.lock().await;
            let mut tx = guard.take().ok_or_else(|| {
                PersistenceError::TransactionError("transaction already resolved".into())
            })?;
            if restore
                && let Err(err) = sqlx::query(SQLITE_BUSY_TIMEOUT_RESET)
                    .execute(&mut *tx)
                    .await
            {
                // Why: restoring the pool default is best-effort; commit must still run.
                // The pool's `after_release` hook resets it again on return.
                tracing::debug!(error = %err, "failed to restore SQLite busy_timeout before commit");
            }
            tx.commit()
                .await
                .map_err(|e| PersistenceError::TransactionError(e.to_string()))?;
            Ok(())
        })
    }

    fn rollback(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        let tx_arc = Arc::clone(&self.tx);
        let restore = self.restore_busy_timeout;
        Box::pin(async move {
            let mut guard = tx_arc.lock().await;
            let mut tx = guard.take().ok_or_else(|| {
                PersistenceError::TransactionError("transaction already resolved".into())
            })?;
            if restore
                && let Err(err) = sqlx::query(SQLITE_BUSY_TIMEOUT_RESET)
                    .execute(&mut *tx)
                    .await
            {
                // Why: restoring the pool default is best-effort; rollback must still run.
                // The pool's `after_release` hook resets it again on return.
                tracing::debug!(error = %err, "failed to restore SQLite busy_timeout before rollback");
            }
            tx.rollback()
                .await
                .map_err(|e| PersistenceError::TransactionError(e.to_string()))?;
            Ok(())
        })
    }
}

pub(crate) fn sqlx_sqlite_row_to_db_row(row: &SqliteRow) -> Result<DbRow, PersistenceError> {
    use sqlx::{Column, Row, TypeInfo, ValueRef};
    let columns: Vec<String> = row.columns().iter().map(|c| c.name().to_string()).collect();
    let mut values = Vec::with_capacity(columns.len());
    for (i, col_name) in columns.iter().enumerate() {
        let raw = row
            .try_get_raw(i)
            .map_err(|e| PersistenceError::DecodeError {
                column: col_name.clone(),
                message: format!("failed to read raw column: {e}"),
            })?;
        let val = if raw.is_null() {
            DbValue::Null
        } else {
            let type_info = raw.type_info();
            let type_name = type_info.name();
            match type_name {
                "BOOLEAN" => row.try_get::<bool, _>(i).map(DbValue::Bool).map_err(|e| {
                    PersistenceError::DecodeError {
                        column: col_name.clone(),
                        message: format!("failed to decode BOOLEAN: {e}"),
                    }
                })?,
                "INTEGER" => row.try_get::<i64, _>(i).map(DbValue::Int).map_err(|e| {
                    PersistenceError::DecodeError {
                        column: col_name.clone(),
                        message: format!("failed to decode INTEGER: {e}"),
                    }
                })?,
                "REAL" => row.try_get::<f64, _>(i).map(DbValue::Float).map_err(|e| {
                    PersistenceError::DecodeError {
                        column: col_name.clone(),
                        message: format!("failed to decode REAL: {e}"),
                    }
                })?,
                "BLOB" => row
                    .try_get::<Vec<u8>, _>(i)
                    .map(DbValue::Bytes)
                    .map_err(|e| PersistenceError::DecodeError {
                        column: col_name.clone(),
                        message: format!("failed to decode BLOB: {e}"),
                    })?,
                "TEXT" => row
                    .try_get::<String, _>(i)
                    .map(DbValue::Text)
                    .map_err(|e| PersistenceError::DecodeError {
                        column: col_name.clone(),
                        message: format!("failed to decode TEXT: {e}"),
                    })?,
                _ => {
                    if let Ok(s) = row.try_get::<String, _>(i) {
                        DbValue::Text(s)
                    } else if let Ok(n) = row.try_get::<i64, _>(i) {
                        DbValue::Int(n)
                    } else if let Ok(f) = row.try_get::<f64, _>(i) {
                        DbValue::Float(f)
                    } else if let Ok(b) = row.try_get::<bool, _>(i) {
                        DbValue::Bool(b)
                    } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(i) {
                        DbValue::Bytes(bytes)
                    } else {
                        return Err(PersistenceError::DecodeError {
                            column: col_name.clone(),
                            message: format!(
                                "unsupported or undecodable column type '{type_name}'"
                            ),
                        });
                    }
                }
            }
        };
        values.push(val);
    }
    Ok(DbRow::new(columns, values))
}

/// Validates SQLite bind placeholders outside string literals, quoted identifiers, and comments
/// so SQLite can never silently bind an unbound placeholder to `NULL` (`RC-02`) or ignore
/// surplus bound values.
///
/// Rejects named placeholders (`:name`, `@name`, non-numeric `$name`) and verifies that
/// `param_count` exactly matches the positional placeholders (`?`, `?NNN`, `$NNN`).
///
/// Why: Delegate SQLite lexical scanning (comments, single/double/backtick quotes, `[...]`
/// identifiers) to `sqlparser = "=0.64.0"` instead of maintaining a hand-rolled byte scanner.
/// `SQLiteDialect` tokenizes `?`, `?NNN`, and `$name` as `Token::Placeholder`, while `:name`
/// and `@name` tokenize as `Token::Colon` / `Token::AtSign` immediately adjacent (`tok.span.end
/// == next.span.start`) to an unquoted `Token::Word` (plus `Token::Number` after `@` or `:`).
/// Fails closed with `PersistenceError::QueryFailed` on `TokenizerError`.
pub(crate) fn validate_sqlite_placeholders(
    statement: &str,
    param_count: usize,
) -> Result<(), PersistenceError> {
    use sqlparser::dialect::SQLiteDialect;
    use sqlparser::tokenizer::{Token, Tokenizer};

    let dialect = SQLiteDialect {};
    let sanitized =
        crate::persistence::backend::sanitize_non_nested_block_comments(statement, &dialect)?;
    let tokens = Tokenizer::new(&dialect, &sanitized)
        .tokenize_with_location()
        .map_err(|e| {
            PersistenceError::QueryFailed(format!("failed to tokenize SQLite SQL: {e}"))
        })?;

    let mut max_required: usize = 0;
    let mut next_positional: usize = 1;

    for (idx, tok) in tokens.iter().enumerate() {
        match &tok.token {
            Token::Placeholder(placeholder) => {
                // Why: SQLite allows `$` inside an unquoted identifier (e.g. `price$usd`),
                // which `sqlparser`'s `SQLiteDialect` splits into `Word("price")` immediately
                // adjacent to `Placeholder("$usd")`. Preserve identifiers containing `$` while
                // still validating standalone `$...` bind parameters.
                if placeholder.starts_with('$')
                    && idx > 0
                    && let Some(prev) = tokens.get(idx - 1)
                    && prev.span.end == tok.span.start
                    && (matches!(&prev.token, Token::Word(w) if w.quote_style.is_none())
                        || matches!(&prev.token, Token::Placeholder(p) if p.starts_with('$')))
                {
                    continue;
                }

                if placeholder == "?" {
                    max_required = max_required.max(next_positional);
                    next_positional = max_required.saturating_add(1);
                } else if let Some(rest) = placeholder.strip_prefix('?') {
                    let pos = parse_positive_placeholder_index(rest, placeholder)?;
                    max_required = max_required.max(pos);
                    next_positional = max_required.saturating_add(1);
                } else if let Some(rest) = placeholder.strip_prefix('$') {
                    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                        let pos = parse_positive_placeholder_index(rest, placeholder)?;
                        max_required = max_required.max(pos);
                        next_positional = max_required.saturating_add(1);
                    } else {
                        return Err(PersistenceError::QueryFailed(format!(
                            "statement contains unsupported SQLite named placeholder '{placeholder}'"
                        )));
                    }
                } else {
                    return Err(PersistenceError::QueryFailed(format!(
                        "statement contains unsupported SQLite placeholder '{placeholder}'"
                    )));
                }
            }
            Token::Colon => {
                if let Some(next) = tokens.get(idx + 1)
                    && tok.span.end == next.span.start
                    && (matches!(&next.token, Token::Word(w) if w.quote_style.is_none())
                        || matches!(&next.token, Token::Number(_, _)))
                {
                    return Err(PersistenceError::QueryFailed(
                        "statement contains unsupported SQLite named placeholder ':'".into(),
                    ));
                }
            }
            Token::AtSign => {
                if let Some(next) = tokens.get(idx + 1)
                    && tok.span.end == next.span.start
                    && (matches!(&next.token, Token::Word(w) if w.quote_style.is_none())
                        || matches!(&next.token, Token::Number(_, _)))
                {
                    return Err(PersistenceError::QueryFailed(
                        "statement contains unsupported SQLite named placeholder '@'".into(),
                    ));
                }
            }
            _ => {}
        }
    }

    if param_count < max_required {
        return Err(PersistenceError::QueryFailed(format!(
            "SQLite statement requires at least {max_required} bound parameter(s), but only {param_count} provided"
        )));
    }
    if param_count > max_required {
        return Err(PersistenceError::QueryFailed(format!(
            "SQLite statement binds {param_count} parameter(s), but only {max_required} placeholder(s) are present"
        )));
    }

    Ok(())
}

fn parse_positive_placeholder_index(
    digits: &str,
    placeholder: &str,
) -> Result<usize, PersistenceError> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(PersistenceError::QueryFailed(format!(
            "invalid SQLite positional placeholder '{placeholder}'"
        )));
    }
    let idx = digits.parse::<usize>().map_err(|err| {
        PersistenceError::QueryFailed(format!(
            "SQLite positional placeholder '{placeholder}' index out of range: {err}"
        ))
    })?;
    if idx == 0 {
        return Err(PersistenceError::QueryFailed(format!(
            "SQLite positional placeholder '{placeholder}' must be >= 1"
        )));
    }
    Ok(idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sqlite_tx_rejects_unbound_placeholders_with_empty_params() {
        let pool = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        let backend = SqliteBackend::from_pool(pool);

        backend
            .execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, note TEXT)")
            .await
            .expect("create table");
        backend
            .execute("INSERT INTO notes (id, note) VALUES (1, 'original')")
            .await
            .expect("seed row");

        let tx = backend.begin_transaction().await.expect("begin tx");

        for stmt in [
            "UPDATE notes SET note = :note WHERE id = 1",
            "UPDATE notes SET note = :1 WHERE id = 1",
            "UPDATE notes SET note = ? WHERE id = 1",
            "UPDATE notes SET note = ?1 WHERE id = 1",
            "UPDATE notes SET note = @note WHERE id = 1",
            "UPDATE notes SET note = @1 WHERE id = 1",
            "UPDATE notes SET note = $note WHERE id = 1",
        ] {
            let err = tx
                .execute_params(stmt, &[])
                .await
                .expect_err(&format!("expected unbound placeholder error for: {stmt}"));
            assert!(
                matches!(err, PersistenceError::QueryFailed(_)),
                "expected QueryFailed for {stmt}, got {err:?}"
            );
        }

        // Verify original value remained untouched by rejected placeholder statements.
        let note_before_update = tx
            .query_scalar("SELECT note FROM notes WHERE id = 1")
            .await
            .expect("query original note");
        assert_eq!(note_before_update.as_deref(), Some("original"));

        // Unquoted SQLite identifiers containing `$` (e.g. `price$usd`) must pass (#21).
        tx.execute_params("CREATE TABLE prices (price$usd INTEGER);", &[])
            .await
            .expect("unquoted SQLite identifier containing '$' must pass");

        // Quoted literals, quoted identifiers, and comments containing placeholder-like tokens must pass.
        tx.execute_params(
            "/* :note ? */ -- @note $note\nUPDATE notes SET note = 'kept :note ? @a $b' WHERE id = 1",
            &[],
        )
        .await
        .expect("quoted/commented placeholders should be allowed");

        tx.execute_params(
            "CREATE TABLE quoted_ph ([col?] TEXT, `col:name` TEXT, \"col@name\" TEXT);",
            &[],
        )
        .await
        .expect("quoted identifiers containing placeholder characters must pass");

        // Multi-statement raw execution without placeholders continues to work.
        tx.execute("CREATE TABLE extra (id INTEGER); INSERT INTO extra (id) VALUES (42);")
            .await
            .expect("multi-statement without placeholders must succeed");

        // Non-nested SQLite block comments containing an inner `/*` must close at the first `*/`
        // across all managed transaction entrypoints (R4-3).
        tx.execute("INSERT INTO extra (id) VALUES (77) /* example /* marker */")
            .await
            .expect("execute with inner /* in block comment must succeed");
        let v = tx
            .query_scalar("SELECT 1 /* example /* marker */")
            .await
            .expect("query_scalar with inner /* in block comment must succeed");
        assert_eq!(v.as_deref(), Some("1"));
        let rows = tx
            .fetch_all(
                "SELECT id FROM extra WHERE id = 77 /* example /* marker */",
                &[],
            )
            .await
            .expect("fetch_all with inner /* in block comment must succeed");
        assert_eq!(rows.len(), 1);
        let opt = tx
            .fetch_optional(
                "SELECT id FROM extra WHERE id = 77 /* example /* marker */",
                &[],
            )
            .await
            .expect("fetch_optional with inner /* in block comment must succeed");
        assert!(opt.is_some());

        // Overlapping inner opener/closer (`/* /*/`) and nested-comment payloads (`/* /* */ ...`)
        // must close at the first `*/` and reject any trailing transaction-control statement (R5-1).
        for smuggled in [
            "UPDATE notes SET note = 'changed' /* /*/; COMMIT; /* */",
            "UPDATE notes SET note = 'changed' /* /* */ ; COMMIT; /* */ */",
        ] {
            let err = tx
                .execute_params(smuggled, &[])
                .await
                .expect_err(&format!("expected TransactionError for: {smuggled}"));
            assert!(
                matches!(err, PersistenceError::TransactionError(_)),
                "expected TransactionError for {smuggled}, got {err:?}"
            );
        }

        tx.commit().await.expect("commit tx");

        let note = backend
            .query_scalar("SELECT note FROM notes WHERE id = 1")
            .await
            .expect("query note");
        assert_eq!(note.as_deref(), Some("kept :note ? @a $b"));
    }

    #[tokio::test]
    async fn sqlite_tx_rejects_managed_transaction_control_sql() {
        let pool = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        let backend = SqliteBackend::from_pool(pool);
        let tx = backend.begin_transaction().await.expect("begin tx");

        for stmt in ["COMMIT;", "BEGIN;", "ROLLBACK;"] {
            let err = tx
                .execute_params(stmt, &[])
                .await
                .expect_err(&format!("expected TransactionError for {stmt}"));
            assert!(
                matches!(err, PersistenceError::TransactionError(_)),
                "expected TransactionError for {stmt}, got {err:?}"
            );
        }

        // Quoted `[BEGIN]` identifier in SQLite must still execute cleanly.
        tx.execute_params("CREATE TABLE [BEGIN] (id INTEGER PRIMARY KEY);", &[])
            .await
            .expect("bracketed identifier [BEGIN] should be allowed");
        tx.rollback().await.expect("rollback tx");
    }

    #[tokio::test]
    async fn sqlite_backend_and_tx_validate_placeholders_across_all_four_methods() {
        let backend = SqliteBackend::in_memory().await.expect("in-memory sqlite");
        backend
            .execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, tag TEXT)")
            .await
            .expect("create table");
        backend
            .execute_params(
                "INSERT INTO items (id, name, tag) VALUES (?, ?, ?)",
                &[
                    DbValue::Int(1),
                    DbValue::Text("alpha".into()),
                    DbValue::Text("v1".into()),
                ],
            )
            .await
            .expect("valid ? bind");
        backend
            .execute_params(
                "INSERT INTO items (id, name, tag) VALUES ($1, $2, $3)",
                &[
                    DbValue::Int(2),
                    DbValue::Text("beta".into()),
                    DbValue::Text("v2".into()),
                ],
            )
            .await
            .expect("valid $1/$2/$3 bind");

        // Backend: all 4 methods reject empty params, partial binds, and named placeholders.
        for (sql, params) in [
            ("UPDATE items SET name = ? WHERE id = ?", vec![]),
            (
                "UPDATE items SET name = ? WHERE id = ?",
                vec![DbValue::Text("x".into())],
            ),
            (
                "UPDATE items SET name = $1 WHERE id = $2",
                vec![DbValue::Text("x".into())],
            ),
            (
                "UPDATE items SET name = :name WHERE id = 1",
                vec![DbValue::Text("x".into())],
            ),
            (
                "UPDATE items SET name = @name WHERE id = 1",
                vec![DbValue::Text("x".into())],
            ),
            (
                "UPDATE items SET name = $name WHERE id = 1",
                vec![DbValue::Text("x".into())],
            ),
        ] {
            let err = backend
                .execute_params(sql, &params)
                .await
                .expect_err(&format!("execute_params should fail for {sql}"));
            assert!(matches!(err, PersistenceError::QueryFailed(_)));
        }

        for (sql, params) in [
            ("SELECT name FROM items WHERE id = ? AND tag = ?", vec![]),
            (
                "SELECT name FROM items WHERE id = ? AND tag = ?",
                vec![DbValue::Int(1)],
            ),
            (
                "SELECT name FROM items WHERE id = $1 AND tag = $2",
                vec![DbValue::Int(1)],
            ),
            (
                "SELECT name FROM items WHERE id = :id",
                vec![DbValue::Int(1)],
            ),
            (
                "SELECT name FROM items WHERE id = @id",
                vec![DbValue::Int(1)],
            ),
            (
                "SELECT name FROM items WHERE id = $id",
                vec![DbValue::Int(1)],
            ),
        ] {
            assert!(matches!(
                backend.query_scalar_params(sql, &params).await,
                Err(PersistenceError::QueryFailed(_))
            ));
            assert!(matches!(
                backend.fetch_all(sql, &params).await,
                Err(PersistenceError::QueryFailed(_))
            ));
            assert!(matches!(
                backend.fetch_optional(sql, &params).await,
                Err(PersistenceError::QueryFailed(_))
            ));
        }

        // Backend: valid positional `?` and `$1`/`$2` succeed on all read methods.
        assert_eq!(
            backend
                .query_scalar_params(
                    "SELECT name FROM items WHERE id = ? AND tag = ?",
                    &[DbValue::Int(1), DbValue::Text("v1".into())],
                )
                .await
                .unwrap()
                .as_deref(),
            Some("alpha")
        );
        assert_eq!(
            backend
                .fetch_all(
                    "SELECT name FROM items WHERE id = $1 AND tag = $2",
                    &[DbValue::Int(2), DbValue::Text("v2".into())],
                )
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            backend
                .fetch_optional(
                    "SELECT name FROM items WHERE id = ?1 AND tag = ?2",
                    &[DbValue::Int(1), DbValue::Text("v1".into())],
                )
                .await
                .unwrap()
                .is_some()
        );

        // Transaction: all 4 methods enforce the same choke-point.
        let tx = backend.begin_transaction().await.expect("begin tx");
        assert!(matches!(
            tx.execute_params(
                "UPDATE items SET name = ? WHERE id = ?",
                &[DbValue::Text("partial".into())],
            )
            .await,
            Err(PersistenceError::QueryFailed(_))
        ));
        assert!(matches!(
            tx.query_scalar_params("SELECT name FROM items WHERE id = ?", &[])
                .await,
            Err(PersistenceError::QueryFailed(_))
        ));
        assert!(matches!(
            tx.fetch_all(
                "SELECT name FROM items WHERE id = ? AND tag = ?",
                &[DbValue::Int(1)],
            )
            .await,
            Err(PersistenceError::QueryFailed(_))
        ));
        assert!(matches!(
            tx.fetch_optional("SELECT name FROM items WHERE id = :id", &[DbValue::Int(1)],)
                .await,
            Err(PersistenceError::QueryFailed(_))
        ));
        assert_eq!(
            tx.query_scalar_params(
                "SELECT name FROM items WHERE id = $1 AND tag = $2",
                &[DbValue::Int(2), DbValue::Text("v2".into())],
            )
            .await
            .unwrap()
            .as_deref(),
            Some("beta")
        );
        tx.rollback().await.expect("rollback tx");
    }

    #[test]
    fn sqlite_placeholder_validator_enforces_exact_arity() {
        // Exact arity is accepted.
        for (sql, count) in [
            ("SELECT 1", 0),
            ("SELECT ?", 1),
            ("SELECT ?, ?", 2),
            ("SELECT ?1, ?2", 2),
            ("SELECT $1, $2", 2),
            ("SELECT ?2", 2),
            // A sparse index still requires every index up to the maximum.
            ("SELECT ?3, ?", 4),
        ] {
            validate_sqlite_placeholders(sql, count).unwrap_or_else(|err| {
                panic!("expected '{sql}' with {count} param(s) to pass: {err:?}")
            });
        }

        // Under-binds are rejected.
        for (sql, count) in [
            ("SELECT ?", 0),
            ("SELECT ?, ?", 1),
            ("SELECT ?2", 1),
            ("SELECT $1, $2", 1),
            ("SELECT ?3, ?", 3),
        ] {
            let err = validate_sqlite_placeholders(sql, count).expect_err(&format!(
                "expected under-bind rejection for '{sql}'/{count}"
            ));
            assert!(matches!(err, PersistenceError::QueryFailed(_)));
        }

        // Over-binds are rejected too: SQLite silently ignores surplus values.
        for (sql, count) in [
            ("SELECT 1", 1),
            ("SELECT ?", 2),
            ("SELECT ?1", 2),
            ("SELECT ?1, ?2", 3),
            ("SELECT $1", 2),
            ("SELECT ?3, ?", 5),
        ] {
            let err = validate_sqlite_placeholders(sql, count)
                .expect_err(&format!("expected over-bind rejection for '{sql}'/{count}"));
            assert!(
                err.to_string().contains("placeholder(s) are present"),
                "over-bind error should name the placeholder count: {err}"
            );
        }

        // Placeholders inside literals, identifiers, and comments never count.
        for sql in [
            "SELECT '?'",
            "SELECT \"?\", `?`, [?]",
            "SELECT 1 -- ?\n",
            "SELECT 1 /* ? */",
        ] {
            validate_sqlite_placeholders(sql, 0)
                .expect("quoted/commented placeholders must not count");
            assert!(
                validate_sqlite_placeholders(sql, 1).is_err(),
                "'{sql}' has no bindable placeholders, so one bind must be rejected"
            );
        }
    }
}

#[cfg(test)]
mod data_sql_scanners_proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        // Security/parser properties get more than the default 256 cases.
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn validate_sqlite_placeholders_never_panics_on_arbitrary_utf8(s in "\\PC*") {
            let _ = validate_sqlite_placeholders(&s, 0);
        }

        #[test]
        fn validate_sqlite_placeholders_always_rejects_unbound_markers(
            ident in "[a-zA-Z_][a-zA-Z0-9_]{0,14}",
            digits in "[0-9]{1,4}",
        ) {
            for ph in [
                "?".to_string(),
                format!("?{digits}"),
                format!(":{ident}"),
                format!("@{ident}"),
                format!("@{digits}"),
                format!("${ident}"),
            ] {
                let sql = format!("SELECT * FROM t WHERE a = {ph}");
                let err = validate_sqlite_placeholders(&sql, 0)
                    .expect_err(&format!("expected QueryFailed for '{sql}'"));
                prop_assert!(matches!(err, PersistenceError::QueryFailed(_)));
            }
        }

        #[test]
        fn validate_sqlite_placeholders_permits_markers_in_quotes_comments_and_ids(
            ident in "[a-zA-Z_][a-zA-Z0-9_]{0,10}",
            pad in "[a-zA-Z0-9_ ]{0,8}",
        ) {
            let markers = format!("? ?1 :{ident} @{ident} ${ident}");
            for sql in [
                format!("SELECT '{pad} {markers} {pad}';"),
                format!("-- {pad} {markers}\nSELECT 1;"),
                format!("/* {pad} {markers} */ SELECT 1;"),
                format!("SELECT \"{ident}?\" FROM t;"),
                format!("SELECT `{ident}:{ident}` FROM t;"),
                format!("SELECT [{ident}@{ident}] FROM t;"),
            ] {
                prop_assert!(
                    validate_sqlite_placeholders(&sql, 0).is_ok(),
                    "quoted/commented markers must be permitted: {sql}"
                );
            }
        }

        #[test]
        fn validate_sqlite_placeholders_accepts_iff_bound_count_matches(
            tokens in prop::collection::vec(
                prop::sample::select(vec!["?", "?1", "?2", "?3", "$1", "$2", "$3"]),
                0..5,
            ),
            surplus in 1usize..3,
        ) {
            let sql = format!("SELECT * FROM t WHERE a IN ({})", tokens.join(", "));
            // SQLite numbering: a bare `?` takes one past the highest index seen so far.
            let mut max_required = 0usize;
            let mut next_positional = 1usize;
            for token in &tokens {
                let token = *token;
                let pos = if token == "?" {
                    next_positional
                } else {
                    token[1..].parse::<usize>().expect("numeric placeholder index")
                };
                max_required = max_required.max(pos);
                next_positional = max_required + 1;
            }

            prop_assert!(
                validate_sqlite_placeholders(&sql, max_required).is_ok(),
                "exact arity must pass: {sql} with {max_required} param(s)"
            );
            if max_required > 0 {
                prop_assert!(
                    validate_sqlite_placeholders(&sql, max_required - 1).is_err(),
                    "under-bind must fail: {sql} with {} param(s)",
                    max_required - 1
                );
            }
            let over = max_required + surplus;
            prop_assert!(
                validate_sqlite_placeholders(&sql, over).is_err(),
                "over-bind must fail: {sql} with {over} param(s)"
            );
        }
    }
}
