//! Test-only access to the underlying driver pools.
//!
//! Production code must go through [`DatabaseBackend`](crate::persistence::DatabaseBackend)
//! (or a typed wrapper) so SQL validation and transaction guards apply. The
//! inherent `pool()` constructors are being retired; fixtures and tests opt in
//! through this trait instead.

/// Access to a backend's raw driver pool.
///
/// Only available in tests or when the `test-utils` feature is enabled.
pub trait RawPoolAccess {
    /// The `sqlx` pool type for this backend.
    type Pool;

    /// Returns the raw driver pool.
    ///
    /// Bypasses Rume's SQL validation; use only for fixtures and driver-level
    /// setup that no typed API covers.
    fn raw_pool(&self) -> &Self::Pool;
}

#[cfg(feature = "sqlite")]
impl RawPoolAccess for crate::persistence::SqliteBackend {
    type Pool = crate::sql::SqlitePool;

    fn raw_pool(&self) -> &Self::Pool {
        self.pool()
    }
}

#[cfg(feature = "postgres")]
impl RawPoolAccess for crate::persistence::PostgresBackend {
    type Pool = crate::sql::PgPool;

    fn raw_pool(&self) -> &Self::Pool {
        self.pool()
    }
}

#[cfg(feature = "mysql")]
impl RawPoolAccess for crate::persistence::MysqlBackend {
    type Pool = crate::sql::MySqlPool;

    fn raw_pool(&self) -> &Self::Pool {
        self.pool()
    }
}
