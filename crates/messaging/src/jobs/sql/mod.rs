//! One [`JobQueue`](crate::jobs::queue::JobQueue) implementation over any
//! [`DatabaseBackend`].
//!
//! [`SqlJobQueue`] replaces the near-identical `PostgresJobQueue`,
//! `MysqlJobQueue`, and `SqliteJobQueue` bodies. Each dialect still executes its
//! own SQL asset and keeps its own claim strategy:
//!
//! - PostgreSQL claims with a single `UPDATE ... RETURNING` guarded by
//!   `FOR UPDATE SKIP LOCKED`.
//! - MySQL selects with `FOR UPDATE SKIP LOCKED` inside a transaction, then
//!   updates the claimed row before committing.
//! - SQLite claims with a single `UPDATE ... RETURNING`.
//!
//! The historical type names remain available as aliases in the `postgres`,
//! `mysql`, and `sqlite` modules.

mod dialect;
mod repository;
mod row;

#[cfg(test)]
mod tests;

use std::fmt::Debug;
use std::time::Duration;

use rume_data::persistence::backend::DatabaseBackend;
use rume_foundation::sql::SqlDialect;

use crate::jobs::error::JobError;

use dialect::JobSql;

/// Durable background job queue over any [`DatabaseBackend`].
///
/// Use the backend-specific aliases `PostgresJobQueue`, `MysqlJobQueue`, and
/// `SqliteJobQueue` to keep the historical names and constructors.
#[derive(Clone)]
pub struct SqlJobQueue<B: DatabaseBackend> {
    backend: B,
    default_lease_duration: Duration,
}

impl<B: DatabaseBackend> SqlJobQueue<B> {
    pub(crate) fn from_database_backend(backend: B) -> Self {
        Self {
            backend,
            default_lease_duration: Duration::from_secs(60),
        }
    }

    /// Sets the worker claim lease duration.
    pub fn with_lease_duration(mut self, duration: Duration) -> Self {
        self.default_lease_duration = duration;
        self
    }

    /// Returns the wrapped database backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Initializes the `rume_jobs` table and indexes for the backend's dialect.
    pub async fn init_schema(&self) -> Result<(), JobError> {
        let dialect = self.backend.dialect();
        let schema = JobSql::for_dialect(dialect).schema;
        let context = match dialect {
            SqlDialect::Postgres => "failed to init schema",
            SqlDialect::MySql => "failed to init mysql jobs schema",
            SqlDialect::Sqlite => "failed to init sqlite jobs schema",
        };
        self.backend
            .execute(schema)
            .await
            .map_err(|e| JobError::Fatal(format!("{context}: {e}")))?;
        Ok(())
    }
}

impl<B: DatabaseBackend> Debug for SqlJobQueue<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Why: keep the pre-merge `Debug` names so logs from an aliased queue are
        // indistinguishable from the former per-dialect structs.
        let name = match self.backend.dialect() {
            SqlDialect::Postgres => "PostgresJobQueue",
            SqlDialect::MySql => "MysqlJobQueue",
            SqlDialect::Sqlite => "SqliteJobQueue",
        };
        f.debug_struct(name)
            .field("default_lease_duration", &self.default_lease_duration)
            .finish()
    }
}
