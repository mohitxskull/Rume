//! Dialect-keyed asset sets.
//!
//! A `DialectAssets<T>` holds exactly one `T` per supported SQL dialect. The
//! single match over [`SqlDialect`] is exhaustive, so adding a dialect is a
//! compile error in one place; adding a field to an asset struct is a compile
//! error in every dialect constructor until all three supply it.

use rume_foundation::sql::SqlDialect;

/// One value per SQL dialect, selected by [`DialectAssets::for_dialect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialectAssets<T> {
    postgres: T,
    mysql: T,
    sqlite: T,
}

impl<T> DialectAssets<T> {
    /// Builds an asset set from one value per dialect.
    pub const fn new(postgres: T, mysql: T, sqlite: T) -> Self {
        Self {
            postgres,
            mysql,
            sqlite,
        }
    }

    /// Returns the assets for `dialect`.
    ///
    /// The match has no wildcard arm on purpose: a fourth dialect cannot fall
    /// back to SQLite silently.
    pub const fn for_dialect(&self, dialect: SqlDialect) -> &T {
        match dialect {
            SqlDialect::Postgres => &self.postgres,
            SqlDialect::MySql => &self.mysql,
            SqlDialect::Sqlite => &self.sqlite,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_value_for_each_dialect() {
        let assets = DialectAssets::new("pg", "my", "sq");
        assert_eq!(*assets.for_dialect(SqlDialect::Postgres), "pg");
        assert_eq!(*assets.for_dialect(SqlDialect::MySql), "my");
        assert_eq!(*assets.for_dialect(SqlDialect::Sqlite), "sq");
    }
}
