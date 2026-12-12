//! Database migration definitions, runner, and preflight verification.

mod preflight;
mod registry;
mod runner;

pub use preflight::{
    CREATE_MIGRATIONS_TABLE_DDL, audit_migrations, auth_migrations, core_migrations,
    migrations_schema_ddl,
};
pub use registry::{DuplicateMigrationId, MigrationRegistry};
pub use runner::{
    Migration, MigrationSummary, Migrator, RUME_AUDIT_MIGRATION_ID, RUME_AUTH_MIGRATION_ID,
    RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID, RUME_CORE_MIGRATION_ID,
};

#[cfg(test)]
mod tests;
