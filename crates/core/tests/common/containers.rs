//! Shared container fixtures with per-test database isolation.
//!
//! Single path (`LD-12`): the backing servers are provided by GitHub Actions
//! `services:` in CI or by `docker-compose.test.yml` locally, and addressed by
//! `TEST_POSTGRES_URL`, `TEST_MYSQL_URL`, `TEST_REDIS_URL`, `TEST_NATS_URL`, and
//! `TEST_RABBITMQ_URL` (kept separate from ambient `DATABASE_URL` so unrelated
//! tests never observe a leaked URL). There is no `testcontainers` fallback:
//! a missing variable fails fast with the command that starts the services.

#![forbid(unsafe_code)]
#![allow(dead_code)]

use std::cell::RefCell;
use std::time::Duration;

/// Polls `condition` until it returns `true` or `timeout` elapses.
///
/// Why: tests that wait for a server-side TTL/lease/background state must not
/// guess a wall-clock duration with a fixed `sleep`. Polling observes the real
/// state transition and returns as soon as it happens, while the timeout keeps
/// a broken condition from hanging the suite. Uses `tokio::time` so it also
/// works under `#[tokio::test(start_paused = true)]`.
pub async fn wait_until<F, Fut>(timeout: Duration, mut condition: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if condition().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn require_url_value(variable: &str, value: Option<String>) -> String {
    match non_empty(value) {
        Some(value) => value,
        None => panic!(
            "missing {variable}: start services with `docker compose -f docker-compose.test.yml up -d` and export {variable}"
        ),
    }
}

/// Reads a required service URL, failing fast when it is unset or empty.
fn require_env_url(variable: &str) -> String {
    require_url_value(variable, std::env::var(variable).ok())
}

/// Replaces (or appends) the database path of a connection URL, preserving any
/// query string such as `?sslmode=require`.
fn with_database(base: &str, database: &str) -> String {
    let (without_suffix, suffix) = match base.find(['?', '#']) {
        Some(index) => (&base[..index], &base[index..]),
        None => (base, ""),
    };
    let authority_end = without_suffix
        .find("://")
        .map(|scheme_end| {
            let rest = scheme_end + 3;
            without_suffix[rest..]
                .find('/')
                .map(|slash| rest + slash)
                .unwrap_or(without_suffix.len())
        })
        .unwrap_or(without_suffix.len());
    format!("{}/{database}{suffix}", &without_suffix[..authority_end])
}

// ─── Per-test database cleanup ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
enum DatabaseKind {
    #[cfg(feature = "postgres")]
    Postgres,
    #[cfg(feature = "mysql")]
    MySql,
}

/// Drops a per-test database when the test thread exits.
///
/// Why a thread-local guard: call sites only receive a `DatabaseConfig`, so the
/// cleanup cannot be a return value without touching every caller. Thread-local
/// destructors run before the process exits (nextest runs one test per process),
/// and the blocking drop is joined so the database is gone before exit.
struct IsolatedDatabase {
    kind: DatabaseKind,
    admin_url: String,
    db_name: String,
}

impl IsolatedDatabase {
    #[cfg(feature = "postgres")]
    fn postgres(admin_url: String, db_name: String) -> Self {
        Self {
            kind: DatabaseKind::Postgres,
            admin_url,
            db_name,
        }
    }

    #[cfg(feature = "mysql")]
    fn mysql(admin_url: String, db_name: String) -> Self {
        Self {
            kind: DatabaseKind::MySql,
            admin_url,
            db_name,
        }
    }
}

thread_local! {
    static ISOLATED_DATABASES: RefCell<Vec<IsolatedDatabase>> = const { RefCell::new(Vec::new()) };
}

fn register_isolated_database(database: IsolatedDatabase) {
    ISOLATED_DATABASES.with(|databases| databases.borrow_mut().push(database));
}

impl Drop for IsolatedDatabase {
    fn drop(&mut self) {
        #[cfg(any(feature = "postgres", feature = "mysql"))]
        {
            let kind = self.kind;
            let admin_url = self.admin_url.clone();
            let db_name = self.db_name.clone();
            // A fresh OS thread has no ambient Tokio context, so it can own a
            // runtime; joining guarantees the drop finishes before process exit.
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    match kind {
                        #[cfg(feature = "postgres")]
                        DatabaseKind::Postgres => {
                            if let Ok(pool) = sqlx::PgPool::connect(&admin_url).await {
                                let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                                    "DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE)"
                                )))
                                .execute(&pool)
                                .await;
                                pool.close().await;
                            }
                        }
                        #[cfg(feature = "mysql")]
                        DatabaseKind::MySql => {
                            if let Ok(pool) = sqlx::MySqlPool::connect(&admin_url).await {
                                let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                                    "DROP DATABASE IF EXISTS `{db_name}`"
                                )))
                                .execute(&pool)
                                .await;
                                pool.close().await;
                            }
                        }
                    }
                });
            })
            .join();
        }
    }
}

// ─── Service URLs ────────────────────────────────────────────────────────────

#[cfg(any(feature = "postgres", feature = "mysql"))]
use sqlx::AssertSqlSafe;

/// Base PostgreSQL URL: `TEST_POSTGRES_URL` from CI services or Compose.
#[cfg(feature = "postgres")]
pub async fn postgres_base_url() -> String {
    require_env_url("TEST_POSTGRES_URL")
}

/// Base MySQL URL: `TEST_MYSQL_URL` from CI services or Compose.
#[cfg(feature = "mysql")]
pub async fn mysql_base_url() -> String {
    require_env_url("TEST_MYSQL_URL")
}

/// Base Redis URL: `TEST_REDIS_URL` from CI services or Compose.
#[cfg(feature = "redis")]
pub async fn redis_base_url() -> String {
    require_env_url("TEST_REDIS_URL")
}

/// Base NATS URL: `TEST_NATS_URL` from CI services or Compose.
#[cfg(feature = "nats")]
pub async fn nats_base_url() -> String {
    require_env_url("TEST_NATS_URL")
}

/// Base RabbitMQ URL: `TEST_RABBITMQ_URL` from CI services or Compose.
#[cfg(feature = "rabbitmq")]
pub async fn rabbitmq_base_url() -> String {
    require_env_url("TEST_RABBITMQ_URL")
}

// ─── PostgreSQL Isolation ────────────────────────────────────────────────────

#[cfg(feature = "postgres")]
pub async fn create_isolated_postgres_db() -> (String, rume::persistence::config::DatabaseConfig) {
    let base_url = postgres_base_url().await;
    let db_name = format!("test_{}", uuid::Uuid::new_v4().simple());

    let admin_pool = sqlx::PgPool::connect(&base_url)
        .await
        .expect("connect root postgres");
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{db_name}\";")))
        .execute(&admin_pool)
        .await
        .expect("create test db");
    // Never leak the admin connection.
    admin_pool.close().await;

    let config = rume::persistence::config::DatabaseConfig::new(with_database(&base_url, &db_name));
    register_isolated_database(IsolatedDatabase::postgres(base_url, db_name.clone()));
    (db_name, config)
}

#[cfg(feature = "postgres")]
pub async fn create_isolated_postgres_pool(
    max_connections: u32,
) -> (
    String,
    rume::persistence::pool::DatabasePool<rume::persistence::postgres::PostgresBackend>,
) {
    let (db_name, mut config) = create_isolated_postgres_db().await;
    config.max_connections = max_connections;
    config.min_connections = 1;
    // Generous bound: under loaded shared-service CI, pool acquisition can
    // take longer than 5s with parallel tests contending for connections.
    config.connect_timeout_secs = 30;
    config.idle_timeout_secs = Some(10);
    let backend = rume::persistence::postgres::PostgresBackend::new(&config)
        .expect("create postgres backend");
    let pool = rume::persistence::pool::DatabasePool::new(backend, config);
    (db_name, pool)
}

// ─── MySQL Isolation ─────────────────────────────────────────────────────────

#[cfg(feature = "mysql")]
pub async fn create_isolated_mysql_db() -> (String, rume::persistence::config::DatabaseConfig) {
    let base_url = mysql_base_url().await;
    let db_name = format!("test_{}", uuid::Uuid::new_v4().simple());

    let admin_pool = sqlx::MySqlPool::connect(&base_url)
        .await
        .expect("connect root mysql");
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE `{db_name}`;")))
        .execute(&admin_pool)
        .await
        .expect("create mysql test db");
    admin_pool.close().await;

    let config = rume::persistence::config::DatabaseConfig::new(with_database(&base_url, &db_name));
    register_isolated_database(IsolatedDatabase::mysql(base_url, db_name.clone()));
    (db_name, config)
}

#[cfg(feature = "mysql")]
pub async fn create_isolated_mysql_pool(
    max_connections: u32,
) -> (
    String,
    rume::persistence::pool::DatabasePool<rume::persistence::mysql::MysqlBackend>,
) {
    let (db_name, mut config) = create_isolated_mysql_db().await;
    config.max_connections = max_connections;
    config.min_connections = 1;
    let backend =
        rume::persistence::mysql::MysqlBackend::new(&config).expect("create mysql backend");
    let pool = rume::persistence::pool::DatabasePool::new(backend, config);
    (db_name, pool)
}

// ─── Redis Isolation ─────────────────────────────────────────────────────────

#[cfg(feature = "redis")]
pub async fn create_isolated_redis_pool() -> deadpool_redis::Pool {
    let url = redis_base_url().await;
    let pool_cfg = deadpool_redis::Config::from_url(&url);
    pool_cfg
        .create_pool(Some(deadpool_redis::Runtime::Tokio1))
        .expect("create redis pool")
}

#[cfg(feature = "redis")]
pub async fn create_isolated_redis_backend() -> rume::cache::redis::RedisCacheBackend {
    let url = redis_base_url().await;
    // Why a unique prefix: one shared Redis server, isolated keyspaces.
    let prefix = format!("rume:cache:{}:", uuid::Uuid::new_v4().simple());
    rume::cache::redis::RedisCacheBackend::new(&url)
        .expect("create redis backend")
        .try_with_prefix(prefix)
        .expect("valid cache prefix")
}

#[cfg(test)]
mod tests {
    use super::{require_url_value, with_database};

    #[test]
    #[should_panic(
        expected = "missing TEST_THING_URL: start services with `docker compose -f docker-compose.test.yml up -d` and export TEST_THING_URL"
    )]
    fn missing_service_url_fails_fast_with_the_start_command() {
        require_url_value("TEST_THING_URL", None);
    }

    #[test]
    #[should_panic(expected = "missing TEST_THING_URL")]
    fn empty_service_url_is_treated_as_missing() {
        require_url_value("TEST_THING_URL", Some("  ".to_string()));
    }

    #[test]
    fn present_service_url_is_returned_unchanged() {
        assert_eq!(
            require_url_value("TEST_THING_URL", Some("redis://localhost:6379".into())),
            "redis://localhost:6379"
        );
    }

    #[test]
    fn with_database_appends_or_replaces_the_path() {
        assert_eq!(
            with_database("postgres://user:pass@localhost:5432", "test_abc"),
            "postgres://user:pass@localhost:5432/test_abc"
        );
        assert_eq!(
            with_database("postgres://user:pass@localhost:5432/postgres", "test_abc"),
            "postgres://user:pass@localhost:5432/test_abc"
        );
        assert_eq!(
            with_database("postgres://localhost?sslmode=require", "test_abc"),
            "postgres://localhost/test_abc?sslmode=require"
        );
        assert_eq!(
            with_database("mysql://root@localhost:3306/workbench", "test_abc"),
            "mysql://root@localhost:3306/test_abc"
        );
    }

    #[test]
    fn generated_database_names_are_identifier_safe() {
        // The names are `test_` plus a UUID simple form: hex only.
        let name = format!("test_{}", uuid::Uuid::new_v4().simple());
        assert!(name.starts_with("test_"));
        assert!(name[5..].chars().all(|c| c.is_ascii_hexdigit()));
    }
}
