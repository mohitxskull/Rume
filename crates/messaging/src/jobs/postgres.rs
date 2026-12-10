//! Production PostgreSQL-backed durable background job queue.
//!
//! [`PostgresJobQueue`] is an alias over the shared [`SqlJobQueue`]
//! implementation; the PostgreSQL-specific SQL lives in the shared queue module.

use rume_data::sql::PgPool;

use rume_data::persistence::PostgresBackend;

use super::sql::SqlJobQueue;

/// PostgreSQL-backed implementation of [`JobQueue`](super::queue::JobQueue).
pub type PostgresJobQueue = SqlJobQueue<PostgresBackend>;

impl SqlJobQueue<PostgresBackend> {
    /// Schema DDL for durable background jobs.
    pub const SCHEMA: &'static str = crate::sql::PG_JOBS_SCHEMA;

    /// Creates a new PostgreSQL job queue with a 60-second default lease duration.
    pub fn new(pool: PgPool) -> Self {
        Self::from_database_backend(PostgresBackend::from_pool(pool))
    }

    /// Creates a job queue from a [`PostgresBackend`].
    pub fn from_backend(backend: &PostgresBackend) -> Self {
        Self::from_database_backend(backend.clone())
    }

    /// Runs the jobs migrations and creates a queue over `pool`.
    pub async fn connect_and_migrate(pool: PgPool) -> Result<Self, super::error::JobError> {
        Self::from_migrated(PostgresBackend::from_pool(pool)).await
    }

    /// Runs the jobs migrations and creates a queue over an existing PostgreSQL backend.
    pub async fn migrate_and_connect(
        backend: &PostgresBackend,
    ) -> Result<Self, super::error::JobError> {
        Self::from_migrated(backend.clone()).await
    }

    /// Access the underlying connection pool.
    #[cfg(feature = "test-utils")]
    pub fn pool(&self) -> &PgPool {
        rume_data::persistence::RawPoolAccess::raw_pool(self.backend())
    }
}
