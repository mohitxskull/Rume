//! MySQL-backed durable background job queue.
//!
//! [`MysqlJobQueue`] is an alias over the shared [`SqlJobQueue`]
//! implementation; the MySQL-specific SQL lives in the shared queue module.

use rume_data::sql::MySqlPool;

use rume_data::persistence::MysqlBackend;

use super::sql::SqlJobQueue;

/// MySQL-backed implementation of [`JobQueue`](super::queue::JobQueue).
pub type MysqlJobQueue = SqlJobQueue<MysqlBackend>;

impl SqlJobQueue<MysqlBackend> {
    /// Schema DDL for durable background jobs in MySQL.
    pub const SCHEMA: &'static str = crate::sql::MYSQL_JOBS_SCHEMA;

    /// Creates a new MySQL job queue with a 60-second default lease duration.
    pub fn new(pool: MySqlPool) -> Self {
        Self::from_database_backend(MysqlBackend::from_pool(pool))
    }

    /// Creates a job queue from a [`MysqlBackend`].
    pub fn from_backend(backend: &MysqlBackend) -> Self {
        Self::from_database_backend(backend.clone())
    }

    /// Runs the jobs migrations and creates a queue over `pool`.
    pub async fn connect_and_migrate(pool: MySqlPool) -> Result<Self, super::error::JobError> {
        Self::from_migrated(MysqlBackend::from_pool(pool)).await
    }

    /// Runs the jobs migrations and creates a queue over an existing MySQL backend.
    pub async fn migrate_and_connect(
        backend: &MysqlBackend,
    ) -> Result<Self, super::error::JobError> {
        Self::from_migrated(backend.clone()).await
    }

    /// Returns a reference to the underlying MySQL connection pool.
    #[cfg(feature = "test-utils")]
    pub fn pool(&self) -> &MySqlPool {
        rume_data::persistence::RawPoolAccess::raw_pool(self.backend())
    }
}
