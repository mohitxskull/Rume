//! MySQL-backed durable background job queue.
//!
//! [`MysqlJobQueue`] is an alias over the shared [`SqlJobQueue`](super::SqlJobQueue)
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

    /// Returns a reference to the underlying MySQL connection pool.
    pub fn pool(&self) -> &MySqlPool {
        self.backend().pool()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mysql_job_queue_sql_constants_are_populated() {
        assert!(!crate::sql::MYSQL_JOBS_SCHEMA.trim().is_empty());
        assert!(crate::sql::MYSQL_JOBS_CLAIM.contains("FOR UPDATE SKIP LOCKED"));
        assert!(crate::sql::MYSQL_JOBS_CLAIM.contains("ORDER BY priority DESC"));
        assert!(crate::sql::MYSQL_JOBS_DEFER.contains("GREATEST(attempt - 1, 0)"));
    }
}
