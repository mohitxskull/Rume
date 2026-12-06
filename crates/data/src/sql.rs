//! Shared SQL constants owned by `rume-data`.
//!
//! Domain SQL lives with the crate that executes it. What remains here is the
//! generic persistence layer: migrations, seeds, locks, leaders, connection and
//! transaction statements, the audit log, and statements still executed by
//! `rume-data` itself (for example the migration preflight).
//!
//! Why: assets reach consumers through Rust module exports rather than relative
//! cross-crate `include_str!` paths that fail `cargo package`.
//!
//! Driver pool types are re-exported here as well: they already appear in the
//! public `DatabaseBackend`/backend accessors, and this lets higher crates keep
//! pool-taking constructors without a direct `sqlx` dependency.

/// SQLite connection pool type used by [`crate::persistence::SqliteBackend`].
#[cfg(feature = "sqlite")]
pub use sqlx::SqlitePool;

/// PostgreSQL connection pool type used by [`crate::persistence::PostgresBackend`].
#[cfg(feature = "postgres")]
pub use sqlx::PgPool;

/// MySQL connection pool type used by [`crate::persistence::MysqlBackend`].
#[cfg(feature = "mysql")]
pub use sqlx::MySqlPool;

// Core persistence: connection, migration, seed, lock, and leader statements.

/// Schema DDL for the durable `rume_jobs` table in PostgreSQL.
pub const PG_JOBS_SCHEMA: &str = include_str!("../sql/postgres/jobs_schema.sql");

/// Schema DDL for the transactional outbox in PostgreSQL.
pub const PG_OUTBOX_SCHEMA: &str = include_str!("../sql/postgres/outbox_schema.sql");

/// Schema DDL for the transactional outbox in MySQL.
pub const MYSQL_OUTBOX_SCHEMA: &str = include_str!("../sql/mysql/outbox_schema.sql");

/// Schema DDL for the transactional outbox in SQLite.
pub const SQLITE_OUTBOX_SCHEMA: &str = include_str!("../sql/sqlite/outbox_schema.sql");

/// Schema DDL for the `rume_audit_log` table in PostgreSQL.
pub const PG_AUDIT_SCHEMA: &str = include_str!("../sql/postgres/audit_schema.sql");

/// Schema DDL for the `rume_audit_log` table in MySQL.
pub const MYSQL_AUDIT_SCHEMA: &str = include_str!("../sql/mysql/audit_schema.sql");

/// Schema DDL for the `rume_audit_log` table in SQLite.
pub const SQLITE_AUDIT_SCHEMA: &str = include_str!("../sql/sqlite/audit_schema.sql");

/// Session isolation-level statement for MySQL connections.
pub const MYSQL_SET_ISOLATION_LEVEL: &str = include_str!("../sql/mysql/set_isolation_level.sql");

/// Sets transaction-local `app.current_tenant` for PostgreSQL Row-Level Security.
pub const PG_SET_TENANT_CONTEXT: &str = include_str!("../sql/postgres/pg_set_tenant_context.sql");

/// Sets transaction-local `search_path` for PostgreSQL schema-per-tenant isolation.
pub const PG_SET_TENANT_SEARCH_PATH: &str =
    include_str!("../sql/postgres/pg_set_tenant_search_path.sql");

/// Schema DDL for auth and multi-tenancy tables in PostgreSQL.
pub const PG_AUTH_SCHEMA: &str = include_str!("../sql/postgres/auth_schema.sql");

/// Rollback DDL for auth and multi-tenancy tables in PostgreSQL.
pub const PG_AUTH_DOWN: &str = include_str!("../sql/postgres/auth_down.sql");

/// Schema DDL for auth and multi-tenancy tables in MySQL.
pub const MYSQL_AUTH_SCHEMA: &str = include_str!("../sql/mysql/auth_schema.sql");

/// Rollback DDL for auth and multi-tenancy tables in MySQL.
pub const MYSQL_AUTH_DOWN: &str = include_str!("../sql/mysql/auth_down.sql");

/// Schema DDL for auth and multi-tenancy tables in SQLite.
pub const SQLITE_AUTH_SCHEMA: &str = include_str!("../sql/sqlite/auth_schema.sql");

/// Rollback DDL for auth and multi-tenancy tables in SQLite.
pub const SQLITE_AUTH_DOWN: &str = include_str!("../sql/sqlite/auth_down.sql");
