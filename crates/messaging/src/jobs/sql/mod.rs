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

pub(crate) use repository::enqueue_raw_in_tx;
mod row;

#[cfg(test)]
mod tests;

use std::fmt::Debug;
use std::time::Duration;

use rume_data::persistence::backend::DatabaseBackend;
use rume_data::persistence::migration::{Migration, Migrator};
use rume_foundation::sql::SqlDialect;

use crate::jobs::error::JobError;

use dialect::JobSql;

/// Migration identifier for the durable jobs table.
pub const JOBS_MIGRATION_ID: &str = "20261204_100_rume_jobs";

/// Migration identifier for the jobs purge/in-flight indexes.
pub const JOBS_PURGE_INDEXES_MIGRATION_ID: &str = "20261206_002_rume_jobs_purge_indexes";

/// Returns the durable jobs schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    let sql = JobSql::for_dialect(dialect);
    vec![
        Migration::from_sql(
            JOBS_MIGRATION_ID,
            "Initialize Rume durable jobs table",
            sql.schema,
        ),
        Migration::from_sql(
            JOBS_PURGE_INDEXES_MIGRATION_ID,
            "Drop soft-deleted jobs and index purge/in-flight scans",
            sql.purge_indexes,
        ),
    ]
}

/// Durable background job queue over any [`DatabaseBackend`].
///
/// Use the backend-specific aliases `PostgresJobQueue`, `MysqlJobQueue`, and
/// `SqliteJobQueue` to keep the historical names and constructors.
#[derive(Clone)]
pub struct SqlJobQueue<B: DatabaseBackend> {
    backend: B,
    default_lease_duration: Duration,
    clock: std::sync::Arc<dyn rume_foundation::time::Clock>,
}

impl<B: DatabaseBackend> SqlJobQueue<B> {
    /// Wraps an already-configured [`DatabaseBackend`] without running migrations.
    ///
    /// Prefer [`SqlJobQueue::from_migrated`] when the jobs schema may not exist yet.
    pub fn from_database_backend(backend: B) -> Self {
        Self {
            backend,
            default_lease_duration: Duration::from_secs(60),
            clock: std::sync::Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for row timestamps and availability.
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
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

    /// Runs the jobs migrations and returns a queue over `backend`.
    pub async fn from_migrated(backend: B) -> Result<Self, JobError> {
        Migrator::new()
            .add_migrations(migrations(backend.dialect()))
            .run_pending_backend(&backend)
            .await
            .map_err(|e| JobError::Fatal(format!("failed to migrate jobs schema: {e}")))?;
        Ok(Self::from_database_backend(backend))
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
