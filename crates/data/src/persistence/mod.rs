//! First-party persistence integration.
//!
//! Provides connection pool lifecycle management, transactional boundaries,
//! health checks, and database migrations.

pub mod backend;
pub mod builder;
pub mod config;
pub mod conventions;
pub mod dialect;
pub mod error;
pub mod migration;
#[cfg(feature = "mysql")]
pub mod mysql;
pub mod pagination;
pub mod pool;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod query;
pub mod read_write;
pub mod row;
pub mod seed;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod tenancy;

pub use backend::{
    BoxFuture, DatabaseBackend, DatabaseTransaction, DbValue, QueryExecutor, TransactionIsolation,
    validate_sql_identifier, validate_tenant_id,
};
pub use builder::{
    BuiltQuery, DynamicDelete, DynamicInsert, DynamicSelect, DynamicUpdate, SqlDialect,
    expand_in_placeholders,
};
pub use config::DatabaseConfig;
pub use conventions::{
    OptimisticLock, SoftDeletable, execute_cas, execute_cas_tx, soft_delete_update,
    where_not_deleted, where_only_deleted, with_version_check,
};
pub use dialect::DialectAssets;
pub use error::PersistenceError;
pub use migration::{Migration, MigrationSummary, Migrator, RUME_AUTH_MIGRATION_ID};
#[cfg(feature = "mysql")]
pub use mysql::{MariadbBackend, MariadbTransaction, MysqlBackend, MysqlTransaction};
pub use pagination::{CursorCodec, CursorPage, CursorPageRequest, OffsetPage, OffsetPageRequest};
#[cfg(feature = "metrics")]
pub use pool::MetricsRegistryPoolExt;
pub use pool::{ConnectionLease, DatabaseHealthCheck, DatabasePool, PoolStatus};
#[cfg(feature = "postgres")]
pub use postgres::{PostgresBackend, PostgresTransaction};
pub use query::SqlQuery;
pub use read_write::{ReadWriteConfig, ReadWriteHealthCheck, ReadWritePool, ReadWritePoolStatus};
#[cfg(any(test, feature = "test-utils"))]
pub mod raw_pool;
#[cfg(any(test, feature = "test-utils"))]
pub use raw_pool::RawPoolAccess;
pub use row::{DbRow, FromDbValue, FromRow};
pub use seed::{SeedRegistry, SeedReport, Seeder, SqlFileSeeder};
#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteBackend, SqliteTransaction};
pub use tenancy::{TenantIsolationStrategy, TenantPoolRouter};
