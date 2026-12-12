//! Database backend and transaction abstractions.

mod validation;

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;

use crate::persistence::dialect::DialectAssets;
use crate::persistence::error::PersistenceError;
use crate::persistence::row::DbRow;

/// Pinned boxed future type alias for async database traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default audit log insert SQL for PostgreSQL backend.
const BACKEND_AUDIT_INSERT_POSTGRES: &str = include_str!("../../../sql/postgres/audit_insert.sql");
/// Default audit log insert SQL for MySQL backend.
const BACKEND_AUDIT_INSERT_MYSQL: &str = include_str!("../../../sql/mysql/audit_insert.sql");
/// Default audit log insert SQL for SQLite backend.
const BACKEND_AUDIT_INSERT_SQLITE: &str = include_str!("../../../sql/sqlite/audit_insert.sql");

/// Audit-log insert statement, one asset per dialect.
static BACKEND_AUDIT_INSERT: DialectAssets<&'static str> = DialectAssets::new(
    BACKEND_AUDIT_INSERT_POSTGRES,
    BACKEND_AUDIT_INSERT_MYSQL,
    BACKEND_AUDIT_INSERT_SQLITE,
);

/// A portable SQL parameter value supported across database backends.
///
/// ```
/// use rume_data::persistence::DbValue;
///
/// let value = DbValue::from(42_i64);
/// assert_eq!(value, DbValue::Int(42));
/// assert_eq!(DbValue::from("acme"), DbValue::Text("acme".into()));
/// ```
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue {
    /// SQL NULL value.
    Null,
    /// UTF-8 string or text value.
    Text(String),
    /// 64-bit signed integer.
    Int(i64),
    /// 64-bit floating point number.
    Float(f64),
    /// Boolean flag.
    Bool(bool),
    /// Raw byte sequence / BLOB.
    Bytes(Vec<u8>),
}

impl From<&str> for DbValue {
    fn from(s: &str) -> Self {
        DbValue::Text(s.to_string())
    }
}

impl From<String> for DbValue {
    fn from(s: String) -> Self {
        DbValue::Text(s)
    }
}

impl From<&String> for DbValue {
    fn from(s: &String) -> Self {
        DbValue::Text(s.clone())
    }
}

impl From<i8> for DbValue {
    fn from(i: i8) -> Self {
        DbValue::Int(i as i64)
    }
}

impl From<i16> for DbValue {
    fn from(i: i16) -> Self {
        DbValue::Int(i as i64)
    }
}

impl From<i32> for DbValue {
    fn from(i: i32) -> Self {
        DbValue::Int(i as i64)
    }
}

impl From<i64> for DbValue {
    fn from(i: i64) -> Self {
        DbValue::Int(i)
    }
}

impl From<isize> for DbValue {
    fn from(i: isize) -> Self {
        DbValue::Int(i as i64)
    }
}

impl From<u8> for DbValue {
    fn from(u: u8) -> Self {
        DbValue::Int(u as i64)
    }
}

impl From<u16> for DbValue {
    fn from(u: u16) -> Self {
        DbValue::Int(u as i64)
    }
}

impl From<u32> for DbValue {
    fn from(u: u32) -> Self {
        DbValue::Int(u as i64)
    }
}

impl From<u64> for DbValue {
    fn from(u: u64) -> Self {
        if let Ok(i) = i64::try_from(u) {
            DbValue::Int(i)
        } else {
            DbValue::Text(u.to_string())
        }
    }
}

impl From<usize> for DbValue {
    fn from(u: usize) -> Self {
        // Why: Delegate through `u64` rather than casting `u as i64` directly so `usize`
        // values above `i64::MAX` degrade losslessly to `DbValue::Text` instead of wrapping to
        // negative `DbValue::Int` without altering the `DbValue::Int(i64)` wire variant
        // (revisit only if `DbValue` adds an unsigned integer variant).
        Self::from(u as u64)
    }
}

impl From<f32> for DbValue {
    fn from(f: f32) -> Self {
        DbValue::Float(f as f64)
    }
}

impl From<f64> for DbValue {
    fn from(f: f64) -> Self {
        DbValue::Float(f)
    }
}

impl From<bool> for DbValue {
    fn from(b: bool) -> Self {
        DbValue::Bool(b)
    }
}

impl From<Vec<u8>> for DbValue {
    fn from(bytes: Vec<u8>) -> Self {
        DbValue::Bytes(bytes)
    }
}

impl From<&[u8]> for DbValue {
    fn from(bytes: &[u8]) -> Self {
        DbValue::Bytes(bytes.to_vec())
    }
}

impl<T: Into<DbValue>> From<Option<T>> for DbValue {
    fn from(opt: Option<T>) -> Self {
        match opt {
            Some(v) => v.into(),
            None => DbValue::Null,
        }
    }
}

impl<T: Clone + Into<DbValue>> From<&Option<T>> for DbValue {
    fn from(opt: &Option<T>) -> Self {
        match opt {
            Some(v) => v.clone().into(),
            None => DbValue::Null,
        }
    }
}

/// Convenience macro for constructing an array of [`DbValue`] parameters suitable for borrowing as a slice.
#[macro_export]
macro_rules! params {
    ($($val:expr),* $(,)?) => {
        [
            $(
                $crate::persistence::backend::DbValue::from($val)
            ),*
        ]
    };
}

/// Isolation level requested for a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionIsolation {
    /// `READ COMMITTED`: each statement sees only rows committed before it began.
    ReadCommitted,
}

/// Generic interface implemented by database drivers and storage backends.
pub trait DatabaseBackend: Debug + Send + Sync + 'static {
    /// Type of transaction produced by this backend.
    type Transaction: DatabaseTransaction + Clone + 'static;

    /// Verifies connectivity to the database.
    fn ping(&self) -> BoxFuture<'_, Result<(), PersistenceError>>;

    /// Executes a SQL statement directly with bound parameters, returning the number of affected rows.
    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>>;

    /// Executes a SQL or DDL statement directly, returning the number of affected rows.
    fn execute(&self, statement: &str) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        self.execute_params(statement, &[])
    }

    /// Executes a scalar query with bound parameters returning an optional string value.
    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>>;

    /// Executes a scalar query returning an optional string value.
    fn query_scalar(&self, query: &str) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        self.query_scalar_params(query, &[])
    }

    /// Fetches all rows matching the parameterized query as generic [`DbRow`] records.
    fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>>;

    /// Fetches an optional single row matching the parameterized query as a [`DbRow`].
    fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>>;

    /// Fetches exactly one row matching the parameterized query, returning an error if zero rows match.
    fn fetch_one(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<DbRow, PersistenceError>> {
        let stmt = statement.to_string();
        let p = params.to_vec();
        Box::pin(async move {
            self.fetch_optional(&stmt, &p).await?.ok_or_else(|| {
                PersistenceError::QueryFailed("query returned zero rows, expected one".into())
            })
        })
    }

    /// Begins a new transaction.
    fn begin_transaction(&self) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>>;

    /// Begins a transaction with an explicit isolation level where the dialect supports it.
    ///
    /// The default ignores `isolation` and delegates to [`Self::begin_transaction`]; MySQL
    /// overrides it because its isolation level must be set before the transaction starts.
    fn begin_transaction_with_isolation(
        &self,
        isolation: TransactionIsolation,
    ) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
        let _ = isolation;
        self.begin_transaction()
    }

    /// Begins a write-immediate transaction where the dialect distinguishes
    /// deferred vs immediate locks (e.g. `BEGIN IMMEDIATE` on SQLite).
    fn begin_immediate_transaction(
        &self,
    ) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
        self.begin_transaction()
    }

    /// Returns the current number of open physical connections managed by the backend driver.
    fn pool_size(&self) -> u32 {
        0
    }

    /// Returns the number of idle connections currently available in the backend pool.
    fn pool_idle(&self) -> u32 {
        0
    }

    /// Returns whether the underlying driver pool has been closed.
    fn is_closed(&self) -> bool {
        false
    }

    /// Closes the physical database connection pool.
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {})
    }

    /// Returns the SQL dialect of this backend.
    fn dialect(&self) -> rume_foundation::sql::SqlDialect;

    /// Returns the underlying MySQL pool when this backend (or a wrapper around it)
    /// supports session-pinned `GET_LOCK`/`RELEASE_LOCK` migration locking.
    ///
    /// Wrappers around [`crate::persistence::MysqlBackend`] MUST forward this method so
    /// [`crate::persistence::Migrator`] acquires the database-wide migration lock before
    /// reading or mutating `rume_migrations`.
    #[cfg(feature = "mysql")]
    fn mysql_migration_pool(&self) -> Option<&sqlx::MySqlPool> {
        None
    }

    /// Records an audit log event using parameterized query binding.
    #[allow(clippy::too_many_arguments)]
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
        let stmt: &'static str = BACKEND_AUDIT_INSERT.for_dialect(self.dialect());
        let params = vec![
            DbValue::from(id),
            DbValue::from(action),
            DbValue::from(resource),
            DbValue::from(status),
            DbValue::from(actor_id),
            DbValue::from(target_id),
            DbValue::from(ip_address),
            DbValue::from(metadata),
            DbValue::from(created_at),
        ];
        Box::pin(async move {
            self.execute_params(stmt, &params).await?;
            Ok(())
        })
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub(crate) fn map_sqlx_error(err: sqlx::Error) -> PersistenceError {
    match err {
        sqlx::Error::PoolTimedOut => PersistenceError::Timeout,
        sqlx::Error::PoolClosed => PersistenceError::Closed,
        sqlx::Error::Io(e) => PersistenceError::ConnectionFailed(e.to_string()),
        other => PersistenceError::QueryFailed(other.to_string()),
    }
}

// Bridges preserving the `crate::persistence::backend::X` paths used by callers in
// `crates/data/src/persistence/{postgres,mysql,sqlite}.rs` and `migration/runner.rs`; the
// validation items themselves live in the private `validation` module.
#[cfg(feature = "mysql")]
pub(crate) use validation::mysql_sql_causes_implicit_commit;
#[cfg(feature = "sqlite")]
pub(crate) use validation::sanitize_non_nested_block_comments;
#[cfg(feature = "mysql")]
pub(crate) use validation::validate_managed_mysql_transaction_sql;
#[cfg(any(feature = "postgres", feature = "sqlite"))]
pub(crate) use validation::validate_managed_transaction_sql;

#[cfg(feature = "fuzzing")]
pub use validation::fuzz_support;

/// Active transaction handle providing isolated mutation and explicit commit/rollback.
pub trait DatabaseTransaction: Debug + Send + Sync {
    /// Returns the SQL dialect of this transaction.
    fn dialect(&self) -> rume_foundation::sql::SqlDialect;

    /// Executes a parameterized statement within the transaction boundary.
    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>>;

    /// Executes a statement within the transaction boundary.
    fn execute(&self, statement: &str) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        self.execute_params(statement, &[])
    }

    /// Queries a scalar value within the transaction boundary with bound parameters.
    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>>;

    /// Queries a scalar value within the transaction boundary.
    fn query_scalar(&self, query: &str) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        self.query_scalar_params(query, &[])
    }

    /// Fetches all rows matching the parameterized query within the transaction boundary.
    fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>>;

    /// Fetches an optional single row matching the parameterized query within the transaction boundary.
    fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>>;

    /// Fetches exactly one row matching the parameterized query within the transaction boundary.
    fn fetch_one(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<DbRow, PersistenceError>> {
        let stmt = statement.to_string();
        let p = params.to_vec();
        Box::pin(async move {
            self.fetch_optional(&stmt, &p).await?.ok_or_else(|| {
                PersistenceError::QueryFailed("query returned zero rows, expected one".into())
            })
        })
    }

    /// Atomically commits all changes made within this transaction.
    fn commit(&self) -> BoxFuture<'_, Result<(), PersistenceError>>;

    /// Explicitly discards and rolls back all changes made within this transaction.
    fn rollback(&self) -> BoxFuture<'_, Result<(), PersistenceError>>;

    /// Sets the transaction-local PostgreSQL tenant context (`app.current_tenant`) for RLS.
    fn set_tenant_context(&self, tenant_id: &str) -> BoxFuture<'_, Result<(), PersistenceError>> {
        let tenant_id = tenant_id.to_string();
        Box::pin(async move {
            validate_tenant_id(&tenant_id)?;
            if self.dialect() != rume_foundation::sql::SqlDialect::Postgres {
                return Err(PersistenceError::DialectMismatch {
                    query: "set_tenant_context".into(),
                    expected: "postgres".into(),
                    actual: self.dialect().as_str().into(),
                });
            }
            // Why: Use parameterized `set_config('app.current_tenant', $1, true)` instead of
            // string-interpolated `SET LOCAL` because PostgreSQL's `SET LOCAL` does not accept
            // `$1` bind parameters; `set_config(..., true)` binds the tenant ID safely and
            // scopes the GUC to the current transaction.
            self.query_scalar_params(
                crate::sql::PG_SET_TENANT_CONTEXT,
                &[DbValue::from(tenant_id)],
            )
            .await?;
            Ok(())
        })
    }

    /// Sets the transaction-local PostgreSQL `search_path` for schema-per-tenant isolation.
    fn set_tenant_search_path(&self, schema: &str) -> BoxFuture<'_, Result<(), PersistenceError>> {
        let schema = schema.to_string();
        Box::pin(async move {
            validate_sql_identifier(&schema)?;
            if self.dialect() != rume_foundation::sql::SqlDialect::Postgres {
                return Err(PersistenceError::DialectMismatch {
                    query: "set_tenant_search_path".into(),
                    expected: "postgres".into(),
                    actual: self.dialect().as_str().into(),
                });
            }
            // Why: Use parameterized `set_config('search_path', $1, true)` rather than
            // interpolated `SET LOCAL search_path` so the schema name is bound as a parameter
            // and automatically reset when the transaction ends.
            self.query_scalar_params(
                crate::sql::PG_SET_TENANT_SEARCH_PATH,
                &[DbValue::from(schema)],
            )
            .await?;
            Ok(())
        })
    }
}

/// Common execution surface implemented by both a backend and an open
/// transaction.
///
/// Model queries and transaction-scoped queue/workflow operations accept
/// `&impl QueryExecutor`, so the same code runs standalone or inside a caller's
/// transaction without duplicating the SQL.
pub trait QueryExecutor: Send + Sync {
    /// Returns the SQL dialect of the underlying connection.
    fn dialect(&self) -> rume_foundation::sql::SqlDialect;

    /// Executes a parameterized statement.
    fn execute_params<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<u64, PersistenceError>>;

    /// Executes a scalar query with bound parameters.
    fn query_scalar_params<'a>(
        &'a self,
        query: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<Option<String>, PersistenceError>>;

    /// Fetches all rows matching the parameterized query.
    fn fetch_all<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<Vec<DbRow>, PersistenceError>>;

    /// Fetches an optional single row matching the parameterized query.
    fn fetch_optional<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<Option<DbRow>, PersistenceError>>;

    /// Fetches exactly one row, failing when none matches.
    fn fetch_one<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<DbRow, PersistenceError>> {
        Box::pin(async move {
            self.fetch_optional(statement, params)
                .await?
                .ok_or_else(|| {
                    PersistenceError::QueryFailed("query returned zero rows, expected one".into())
                })
        })
    }

    /// Returns the open transaction when this executor is one.
    fn transaction(&self) -> Option<&dyn DatabaseTransaction> {
        None
    }

    /// Starts a transaction when this executor is a backend.
    fn begin<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Box<dyn DatabaseTransaction + 'a>, PersistenceError>> {
        Box::pin(async {
            Err(PersistenceError::QueryFailed(
                "executor is already a transaction".into(),
            ))
        })
    }
}

impl<B: DatabaseBackend + ?Sized> QueryExecutor for &B {
    fn dialect(&self) -> rume_foundation::sql::SqlDialect {
        (**self).dialect()
    }
    fn execute_params<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<u64, PersistenceError>> {
        (**self).execute_params(statement, params)
    }

    fn query_scalar_params<'a>(
        &'a self,
        query: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<Option<String>, PersistenceError>> {
        (**self).query_scalar_params(query, params)
    }

    fn fetch_all<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<Vec<DbRow>, PersistenceError>> {
        (**self).fetch_all(statement, params)
    }

    fn fetch_optional<'a>(
        &'a self,
        statement: &'a str,
        params: &'a [DbValue],
    ) -> BoxFuture<'a, Result<Option<DbRow>, PersistenceError>> {
        (**self).fetch_optional(statement, params)
    }

    fn begin<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<Box<dyn DatabaseTransaction + 'a>, PersistenceError>> {
        Box::pin(async move {
            let tx = (**self).begin_transaction().await?;
            Ok(Box::new(tx) as Box<dyn DatabaseTransaction + 'a>)
        })
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
macro_rules! impl_query_executor_for_transaction {
    ($ty:ty) => {
        impl QueryExecutor for &$ty {
            fn dialect(&self) -> rume_foundation::sql::SqlDialect {
                DatabaseTransaction::dialect(*self)
            }

            fn execute_params<'a>(
                &'a self,
                statement: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<u64, PersistenceError>> {
                DatabaseTransaction::execute_params(*self, statement, params)
            }

            fn query_scalar_params<'a>(
                &'a self,
                query: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<Option<String>, PersistenceError>> {
                DatabaseTransaction::query_scalar_params(*self, query, params)
            }

            fn fetch_all<'a>(
                &'a self,
                statement: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<Vec<DbRow>, PersistenceError>> {
                DatabaseTransaction::fetch_all(*self, statement, params)
            }

            fn fetch_optional<'a>(
                &'a self,
                statement: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<Option<DbRow>, PersistenceError>> {
                DatabaseTransaction::fetch_optional(*self, statement, params)
            }

            fn transaction(&self) -> Option<&dyn DatabaseTransaction> {
                Some(*self)
            }
        }

        impl QueryExecutor for &mut $ty {
            fn dialect(&self) -> rume_foundation::sql::SqlDialect {
                DatabaseTransaction::dialect(*self)
            }

            fn execute_params<'a>(
                &'a self,
                statement: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<u64, PersistenceError>> {
                DatabaseTransaction::execute_params(*self, statement, params)
            }

            fn query_scalar_params<'a>(
                &'a self,
                query: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<Option<String>, PersistenceError>> {
                DatabaseTransaction::query_scalar_params(*self, query, params)
            }

            fn fetch_all<'a>(
                &'a self,
                statement: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<Vec<DbRow>, PersistenceError>> {
                DatabaseTransaction::fetch_all(*self, statement, params)
            }

            fn fetch_optional<'a>(
                &'a self,
                statement: &'a str,
                params: &'a [DbValue],
            ) -> BoxFuture<'a, Result<Option<DbRow>, PersistenceError>> {
                DatabaseTransaction::fetch_optional(*self, statement, params)
            }

            fn transaction(&self) -> Option<&dyn DatabaseTransaction> {
                Some(*self)
            }
        }
    };
}

#[cfg(feature = "sqlite")]
impl_query_executor_for_transaction!(crate::persistence::SqliteTransaction);
#[cfg(feature = "postgres")]
impl_query_executor_for_transaction!(crate::persistence::PostgresTransaction);
#[cfg(feature = "mysql")]
impl_query_executor_for_transaction!(crate::persistence::MysqlTransaction);

/// Validates a tenant identifier for safe persistence and RLS context binding.
pub fn validate_tenant_id(tenant_id: &str) -> Result<(), PersistenceError> {
    if tenant_id.is_empty() || tenant_id.len() > 128 {
        return Err(PersistenceError::QueryFailed(
            "tenant_id must be between 1 and 128 characters".into(),
        ));
    }
    if !tenant_id.chars().all(|c| {
        !c.is_control() && (c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    }) {
        return Err(PersistenceError::QueryFailed(
            "tenant_id contains invalid characters; allowed: [A-Za-z0-9._:-]".into(),
        ));
    }
    Ok(())
}

/// Validates a SQL identifier against PostgreSQL's `NAMEDATALEN - 1` rules.
pub fn validate_sql_identifier(ident: &str) -> Result<(), PersistenceError> {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return Err(PersistenceError::QueryFailed(
            "SQL identifier must not be empty".into(),
        ));
    };
    if ident.len() > 63 {
        return Err(PersistenceError::QueryFailed(
            "SQL identifier exceeds PostgreSQL NAMEDATALEN - 1 (63) limit".into(),
        ));
    }
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(PersistenceError::QueryFailed(
            "SQL identifier must match ^[a-zA-Z_][a-zA-Z0-9_]{0,62}$".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_value_from_usize_handles_values_above_i64_max() {
        assert_eq!(DbValue::from(42usize), DbValue::Int(42));
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            DbValue::from(usize::MAX),
            DbValue::Text(usize::MAX.to_string())
        );
    }

    #[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
    #[test]
    fn map_sqlx_error_preserves_driver_classifications() {
        assert!(matches!(
            map_sqlx_error(sqlx::Error::PoolTimedOut),
            PersistenceError::Timeout
        ));
        assert!(matches!(
            map_sqlx_error(sqlx::Error::PoolClosed),
            PersistenceError::Closed
        ));
        let io_err = sqlx::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "peer reset",
        ));
        assert!(matches!(
            map_sqlx_error(io_err),
            PersistenceError::ConnectionFailed(msg) if msg.contains("peer reset")
        ));
        assert!(matches!(
            map_sqlx_error(sqlx::Error::RowNotFound),
            PersistenceError::QueryFailed(_)
        ));
    }

    #[test]
    fn validate_tenant_id_and_sql_identifier_reject_injection_and_control_chars() {
        // Valid tenant IDs
        assert!(validate_tenant_id("tenant-123_abc.def:01").is_ok());
        assert!(validate_tenant_id(&"a".repeat(128)).is_ok());

        // Invalid tenant IDs
        assert!(validate_tenant_id("").is_err());
        assert!(validate_tenant_id(&"a".repeat(129)).is_err());
        assert!(validate_tenant_id("t1\0").is_err());
        assert!(validate_tenant_id("t1\n").is_err());
        assert!(validate_tenant_id("t1'; DROP TABLE users;--").is_err());
        assert!(validate_tenant_id("t1/../../etc").is_err());
        assert!(validate_tenant_id("t1 space").is_err());

        // Valid SQL identifiers
        assert!(validate_sql_identifier("tenant_acme").is_ok());
        assert!(validate_sql_identifier("_private_1").is_ok());
        assert!(validate_sql_identifier(&"a".repeat(63)).is_ok());

        // Invalid SQL identifiers
        assert!(validate_sql_identifier("").is_err());
        assert!(validate_sql_identifier("1leading_digit").is_err());
        assert!(validate_sql_identifier("has-hyphen").is_err());
        assert!(validate_sql_identifier("has.dot").is_err());
        assert!(validate_sql_identifier("a; DROP SCHEMA public").is_err());
        assert!(validate_sql_identifier(&"a".repeat(64)).is_err());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn database_transaction_set_tenant_context_fails_closed_on_sqlite() {
        let backend = crate::persistence::SqliteBackend::in_memory()
            .await
            .expect("sqlite in-memory");
        let tx = backend.begin_transaction().await.unwrap();

        let ctx_err = tx.set_tenant_context("tenant-1").await.unwrap_err();
        assert!(matches!(
            ctx_err,
            PersistenceError::DialectMismatch {
                expected,
                actual,
                ..
            } if expected == "postgres" && actual == "sqlite"
        ));

        let sp_err = tx.set_tenant_search_path("tenant_1").await.unwrap_err();
        assert!(matches!(
            sp_err,
            PersistenceError::DialectMismatch {
                expected,
                actual,
                ..
            } if expected == "postgres" && actual == "sqlite"
        ));

        tx.rollback().await.unwrap();
    }
}
