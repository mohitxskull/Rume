//! Isolated database and transaction fixtures for test isolation.

#[cfg(any(feature = "sqlite", feature = "mysql"))]
use rume_data::persistence::DatabaseConfig;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use rume_data::persistence::{DatabaseBackend, DatabasePool};
use rume_data::persistence::{DatabaseTransaction, PersistenceError};
#[cfg(feature = "sqlite")]
use std::path::{Path, PathBuf};
#[cfg(all(test, feature = "sqlite"))]
use std::sync::Arc;

#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;
mod rollback;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "postgres")]
mod template;
#[cfg(all(test, feature = "sqlite"))]
mod tests;
mod transaction;

#[cfg(feature = "mysql")]
pub use mysql::MysqlDatabaseFixture;
#[cfg(feature = "postgres")]
pub use postgres::PostgresSchemaFixture;
pub use rollback::{RollbackTestPool, SavepointTransaction};
#[cfg(feature = "sqlite")]
pub use sqlite::SqliteTestFixture;
#[cfg(feature = "postgres")]
pub use template::PostgresTemplateFixture;
pub use transaction::TestTransactionFixture;
