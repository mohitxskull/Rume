//! Canonical SQL dialect identifier shared by every Rume crate.
//!
//! Rume supports exactly three SQL dialects. Keeping them in one enum prevents
//! the silent string fallbacks that previously let an unknown backend name
//! compile into the SQLite branch of a dialect-specific query.

use std::fmt;
use std::str::FromStr;

/// A SQL dialect supported by Rume persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SqlDialect {
    /// PostgreSQL (`"..."` identifiers, `$1, $2, ...` placeholders).
    Postgres,
    /// MySQL / MariaDB (`` `...` `` identifiers, `?` placeholders).
    MySql,
    /// SQLite (`"..."` identifiers, `?` placeholders).
    Sqlite,
}

impl SqlDialect {
    /// Returns the canonical lowercase dialect name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
            Self::Sqlite => "sqlite",
        }
    }

    /// Returns the bind placeholder for the 1-based parameter `index`.
    ///
    /// PostgreSQL uses numbered `$N` placeholders; MySQL and SQLite use `?`.
    pub fn placeholder(self, index: usize) -> String {
        match self {
            Self::Postgres => format!("${index}"),
            Self::MySql | Self::Sqlite => "?".to_string(),
        }
    }

    /// Quotes `ident` as an identifier for this dialect.
    ///
    /// This performs no validation: callers that accept untrusted identifiers
    /// must validate them first.
    pub fn quote_ident(self, ident: &str) -> String {
        match self {
            Self::MySql => format!("`{ident}`"),
            Self::Postgres | Self::Sqlite => format!("\"{ident}\""),
        }
    }

    /// Infers the dialect from a database URL or connection string.
    ///
    /// Accepts `postgres://`/`postgresql://`, `mysql://`/`mariadb://`, SQLite
    /// URLs (`sqlite:...`), and bare SQLite file paths ending in `.db` or
    /// `.sqlite`.
    pub fn from_database_url(url: &str) -> Result<Self, ParseSqlDialectError> {
        let url = url.trim();

        // Why: the scheme is authoritative. Matching substrings made
        // `postgres-backup.sqlite` look like Postgres and `MySQLite.db` fail.
        if let Some((scheme, _)) = url.split_once(':') {
            match scheme.to_ascii_lowercase().as_str() {
                "postgres" | "postgresql" => return Ok(Self::Postgres),
                "mysql" | "mariadb" => return Ok(Self::MySql),
                "sqlite" => return Ok(Self::Sqlite),
                _ => {}
            }
        }

        let path = url.split(['?', '#']).next().unwrap_or(url);
        let path = path.to_ascii_lowercase();
        if path.ends_with(".sqlite") || path.ends_with(".sqlite3") || path.ends_with(".db") {
            return Ok(Self::Sqlite);
        }

        Err(ParseSqlDialectError {
            value: url.to_string(),
        })
    }

    /// Selects the value belonging to this dialect.
    ///
    /// Replaces the hand-written `select_sql(postgres, mysql, sqlite)` helpers
    /// that were duplicated across stores.
    pub fn select<T>(self, postgres: T, mysql: T, sqlite: T) -> T {
        match self {
            Self::Postgres => postgres,
            Self::MySql => mysql,
            Self::Sqlite => sqlite,
        }
    }
}

impl fmt::Display for SqlDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SqlDialect {
    type Err = ParseSqlDialectError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" => Ok(Self::Postgres),
            "mysql" | "mariadb" => Ok(Self::MySql),
            "sqlite" => Ok(Self::Sqlite),
            _ => Err(ParseSqlDialectError {
                value: s.to_string(),
            }),
        }
    }
}

/// Error returned when a dialect name or database URL is not recognized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseSqlDialectError {
    value: String,
}

impl ParseSqlDialectError {
    /// The unrecognized dialect name or URL.
    pub fn value(&self) -> &str {
        &self.value
    }
}

impl fmt::Display for ParseSqlDialectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unsupported SQL dialect '{}' (expected postgres, mysql, or sqlite)",
            self.value
        )
    }
}

impl std::error::Error for ParseSqlDialectError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_case_insensitively() {
        assert_eq!(
            "postgres".parse::<SqlDialect>().unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!(
            "PostgreSQL".parse::<SqlDialect>().unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!("mariadb".parse::<SqlDialect>().unwrap(), SqlDialect::MySql);
        assert_eq!("SQLite".parse::<SqlDialect>().unwrap(), SqlDialect::Sqlite);
        assert!("oracle".parse::<SqlDialect>().is_err());
    }

    #[test]
    fn round_trips_through_as_str() {
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql, SqlDialect::Sqlite] {
            assert_eq!(dialect.as_str().parse::<SqlDialect>().unwrap(), dialect);
            assert_eq!(dialect.to_string(), dialect.as_str());
        }
    }

    #[test]
    fn placeholders_and_identifiers_follow_dialect() {
        assert_eq!(SqlDialect::Postgres.placeholder(1), "$1");
        assert_eq!(SqlDialect::Postgres.placeholder(7), "$7");
        assert_eq!(SqlDialect::MySql.placeholder(3), "?");
        assert_eq!(SqlDialect::Sqlite.placeholder(3), "?");
        assert_eq!(SqlDialect::Postgres.quote_ident("users"), "\"users\"");
        assert_eq!(SqlDialect::Sqlite.quote_ident("users"), "\"users\"");
        assert_eq!(SqlDialect::MySql.quote_ident("users"), "`users`");
    }

    #[test]
    fn selects_the_value_for_the_dialect() {
        assert_eq!(SqlDialect::Postgres.select("pg", "my", "lite"), "pg");
        assert_eq!(SqlDialect::MySql.select("pg", "my", "lite"), "my");
        assert_eq!(SqlDialect::Sqlite.select("pg", "my", "lite"), "lite");
    }

    #[test]
    fn infers_dialect_from_database_urls() {
        assert_eq!(
            SqlDialect::from_database_url("postgres://user:pass@db/app").unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!(
            SqlDialect::from_database_url("postgresql://db/app").unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!(
            SqlDialect::from_database_url("mysql://db/app").unwrap(),
            SqlDialect::MySql
        );
        assert_eq!(
            SqlDialect::from_database_url("mariadb://db/app").unwrap(),
            SqlDialect::MySql
        );
        assert_eq!(
            SqlDialect::from_database_url("sqlite::memory:").unwrap(),
            SqlDialect::Sqlite
        );
        assert_eq!(
            SqlDialect::from_database_url("app.db").unwrap(),
            SqlDialect::Sqlite
        );
        assert_eq!(
            SqlDialect::from_database_url("data/app.sqlite").unwrap(),
            SqlDialect::Sqlite
        );
        assert!(SqlDialect::from_database_url("oracle://db").is_err());
    }

    #[test]
    fn database_url_scheme_wins_over_filename_substrings() {
        // Extension-first heuristics must not be fooled by a scheme-like prefix.
        assert_eq!(
            SqlDialect::from_database_url("postgres-backup.sqlite").unwrap(),
            SqlDialect::Sqlite
        );
        assert_eq!(
            SqlDialect::from_database_url("MySQLite.db").unwrap(),
            SqlDialect::Sqlite
        );
        // An explicit scheme is authoritative even when the path has another extension.
        assert_eq!(
            SqlDialect::from_database_url("postgres://db/app.sqlite").unwrap(),
            SqlDialect::Postgres
        );
        assert_eq!(
            SqlDialect::from_database_url("SQLITE:memory:").unwrap(),
            SqlDialect::Sqlite
        );
        assert_eq!(
            SqlDialect::from_database_url("file:data/app.db").unwrap(),
            SqlDialect::Sqlite
        );
        assert!(SqlDialect::from_database_url("app.sql").is_err());
    }
}
