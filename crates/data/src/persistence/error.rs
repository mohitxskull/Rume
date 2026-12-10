//! Persistence error types.

use thiserror::Error;

/// Errors that can occur during database operations, connection management, or migrations.
#[derive(Debug, Error)]
pub enum PersistenceError {
    /// Failed to establish a database connection.
    #[error("connection failed: {0}")]
    ConnectionFailed(String),

    /// Connection pool is exhausted and cannot serve the request within timeout.
    #[error("connection pool exhausted: active={active}, max={max}")]
    PoolExhausted {
        /// Currently active connections.
        active: u32,
        /// Configured maximum.
        max: u32,
    },

    /// An explicit transaction failed during execution.
    #[error("transaction error: {0}")]
    TransactionError(String),

    /// A transaction was rolled back due to an error.
    #[error("transaction rolled back: {0}")]
    TransactionRolledBack(String),

    /// A database migration failed.
    #[error("migration '{migration}' failed: {message}")]
    MigrationError {
        /// Migration identifier.
        migration: String,
        /// Failure message.
        message: String,
    },

    /// Stored checksum for an applied migration does not match the current definition.
    #[error("migration '{migration}' checksum mismatch: expected {expected}, found {actual}")]
    MigrationChecksumMismatch {
        /// Migration identifier.
        migration: String,
        /// Stored checksum.
        expected: String,
        /// Current checksum.
        actual: String,
    },

    /// Pending migrations exist that have not been applied.
    #[error("unapplied pending migrations detected: {0:?}")]
    PendingMigrations(Vec<String>),

    /// Attempted to rollback a migration that has no down migration script.
    #[error("cannot rollback irreversible migration '{0}': missing down_sql")]
    IrreversibleMigration(String),

    /// Database pool or connection is already closed.
    #[error("database is closed")]
    Closed,

    /// Connection acquisition or operation timed out.
    #[error("database operation timed out")]
    Timeout,

    /// Statement or query execution failed.
    #[error("query execution failed: {0}")]
    QueryFailed(String),

    /// A query asset specified a target dialect that does not match the active backend.
    #[error(
        "SQL dialect mismatch for query '{query}': expected '{expected}', active backend is '{actual}'"
    )]
    DialectMismatch {
        /// Query asset name.
        query: String,
        /// Dialect the asset targets.
        expected: String,
        /// Active backend dialect.
        actual: String,
    },

    /// The requested column was not found in the result row schema.
    #[error("column '{0}' not found in result row")]
    ColumnNotFound(String),

    /// A column or value could not be decoded into the requested Rust type.
    #[error("failed to decode column '{column}': {message}")]
    DecodeError {
        /// Column that failed to decode.
        column: String,
        /// Decode failure message.
        message: String,
    },

    /// Optimistic lock version conflict detected during update or delete.
    #[error(
        "optimistic lock version conflict on '{entity}': expected {expected}, actual {actual:?}"
    )]
    VersionConflict {
        /// Entity or table name.
        entity: String,
        /// Expected version.
        expected: i64,
        /// Actual stored version.
        actual: Option<i64>,
    },
}

impl From<PersistenceError> for rume_foundation::error::AppError {
    fn from(err: PersistenceError) -> Self {
        match err {
            PersistenceError::VersionConflict { .. } => {
                Self::conflict("The resource was modified by another request. Please retry.")
            }
            other => {
                // Why: raw driver/broker strings leak hosts, SQL, and secrets
                // through ProblemDetails.detail; log them and stay opaque.
                tracing::error!(error = %other, "persistence operation failed");
                Self::internal("database operation failed")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_conflict_converts_to_app_error_conflict() {
        let err = PersistenceError::VersionConflict {
            entity: "users".to_string(),
            expected: 2,
            actual: Some(3),
        };
        let app_err: rume_foundation::error::AppError = err.into();
        assert_eq!(app_err.status_code().as_u16(), 409);
        assert!(matches!(
            app_err,
            rume_foundation::error::AppError::Conflict {
                code: "CONFLICT",
                ..
            }
        ));
    }
}
