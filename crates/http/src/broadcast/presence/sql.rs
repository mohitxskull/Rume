//! SQL-backed presence store shared by the PostgreSQL, MySQL, and SQLite backends.
//!
//! One row per `(tenant_id, channel, member_id)` holds the serialized member and
//! its expiry in milliseconds. Every operation prunes expired rows for its own
//! `(tenant, channel)` scope first, so a dropped connection disappears without a
//! background sweeper, and a query can never observe a member from another
//! tenant.

use std::time::Duration;

use rume_data::persistence::backend::{DatabaseBackend, DbValue};
use rume_data::persistence::error::PersistenceError;
use rume_data::persistence::migration::Migration;
use rume_messaging::events::BoxFuture;

use crate::broadcast::registry::Member;

use super::{
    DEFAULT_PRESENCE_TTL, PresenceError, PresenceStore, decode_member, encode_member, now_ms,
    presence_key,
};

/// Canonical migration identifier for the SQL presence table.
pub const RUME_PRESENCE_MIGRATION_ID: &str = "20261204_001_rume_presence_members";

const PRESENCE_TABLE: &str = "rume_presence_members";
const PRESENCE_SCHEMA: &str = include_str!("../../../sql/presence/schema.sql");
const PRESENCE_MYSQL_SCHEMA: &str = include_str!("../../../sql/presence/mysql/schema.sql");
const PRESENCE_DOWN: &str = include_str!("../../../sql/presence/down.sql");

/// Returns the presence-table [`Migration`] for `dialect`, or `None` when the
/// dialect is unsupported.
///
/// The migration is intentionally **not** part of
/// [`Migrator::with_rume_core`](rume_data::persistence::migration::Migrator::with_rume_core):
/// `rume-data` must never depend on `rume-http`. Register it with the
/// application's migrator instead, for example through the facade:
///
/// ```text
/// use rume::persistence::migration::Migrator;
///
/// let migrator = Migrator::new()
///     .add_migration(rume::realtime::presence_migration("postgres").unwrap());
/// ```
///
/// PostgreSQL and SQLite share the same portable DDL; MySQL has its own table
/// DDL because it does not support `CREATE INDEX IF NOT EXISTS` or unbounded
/// `TEXT` primary-key columns.
pub fn presence_migration(dialect: &str) -> Option<Migration> {
    let up_sql = match dialect {
        "postgres" | "sqlite" => PRESENCE_SCHEMA,
        "mysql" => PRESENCE_MYSQL_SCHEMA,
        _ => return None,
    };
    Some(
        Migration::from_sql(
            RUME_PRESENCE_MIGRATION_ID,
            "Initialize Rume presence members table",
            up_sql,
        )
        .with_down(PRESENCE_DOWN),
    )
}

/// SQL dialect capabilities needed by the presence statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresenceDialect {
    Postgres,
    Mysql,
    Sqlite,
}

impl PresenceDialect {
    fn from_backend<B: DatabaseBackend>(backend: &B) -> Result<Self, PresenceError> {
        match backend.dialect() {
            "postgres" => Ok(Self::Postgres),
            "mysql" => Ok(Self::Mysql),
            "sqlite" => Ok(Self::Sqlite),
            other => {
                // Why: the upsert and placeholder syntax below is only verified for
                // these dialects; fail closed instead of emitting wrong SQL.
                tracing::error!(
                    dialect = other,
                    "sql presence store requires a postgres, mysql, or sqlite backend"
                );
                Err(PresenceError::Backend)
            }
        }
    }

    fn placeholder(self, index: usize) -> String {
        match self {
            Self::Postgres => format!("${index}"),
            Self::Mysql | Self::Sqlite => "?".to_string(),
        }
    }

    fn placeholders(self, count: usize) -> String {
        (1..=count)
            .map(|index| self.placeholder(index))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn join_sql(dialect: PresenceDialect) -> String {
    let values = dialect.placeholders(5);
    match dialect {
        PresenceDialect::Postgres | PresenceDialect::Sqlite => format!(
            "INSERT INTO {PRESENCE_TABLE} (tenant_id, channel, member_id, member_json, expires_at) \
             VALUES ({values}) \
             ON CONFLICT (tenant_id, channel, member_id) \
             DO UPDATE SET member_json = excluded.member_json, expires_at = excluded.expires_at"
        ),
        PresenceDialect::Mysql => format!(
            "INSERT INTO {PRESENCE_TABLE} (tenant_id, channel, member_id, member_json, expires_at) \
             VALUES ({values}) AS new \
             ON DUPLICATE KEY UPDATE member_json = new.member_json, expires_at = new.expires_at"
        ),
    }
}

fn prune_sql(dialect: PresenceDialect) -> String {
    format!(
        "DELETE FROM {PRESENCE_TABLE} \
         WHERE tenant_id = {} AND channel = {} AND expires_at <= {}",
        dialect.placeholder(1),
        dialect.placeholder(2),
        dialect.placeholder(3)
    )
}

fn leave_sql(dialect: PresenceDialect) -> String {
    format!(
        "DELETE FROM {PRESENCE_TABLE} \
         WHERE tenant_id = {} AND channel = {} AND member_id = {}",
        dialect.placeholder(1),
        dialect.placeholder(2),
        dialect.placeholder(3)
    )
}

fn members_sql(dialect: PresenceDialect) -> String {
    format!(
        "SELECT member_id, member_json FROM {PRESENCE_TABLE} \
         WHERE tenant_id = {} AND channel = {} AND expires_at > {} \
         ORDER BY member_id",
        dialect.placeholder(1),
        dialect.placeholder(2),
        dialect.placeholder(3)
    )
}

fn heartbeat_sql(dialect: PresenceDialect) -> String {
    format!(
        "UPDATE {PRESENCE_TABLE} SET expires_at = {} \
         WHERE tenant_id = {} AND channel = {} AND member_id = {} AND expires_at > {}",
        dialect.placeholder(1),
        dialect.placeholder(2),
        dialect.placeholder(3),
        dialect.placeholder(4),
        dialect.placeholder(5)
    )
}

fn purge_expired_sql(dialect: PresenceDialect) -> String {
    format!(
        "DELETE FROM {PRESENCE_TABLE} WHERE expires_at <= {}",
        dialect.placeholder(1)
    )
}

fn expiry_from(now: i64, ttl: Duration) -> i64 {
    let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
    now.saturating_add(ttl_ms)
}

fn sql_presence_error(operation: &'static str, err: PersistenceError) -> PresenceError {
    // Why: persistence errors can embed SQL, connection details, or row data; log
    // them server-side and return the opaque typed error.
    tracing::error!(error = %err, operation, "sql presence operation failed");
    PresenceError::Backend
}

/// Multi-instance [`PresenceStore`] backed by a SQL table.
///
/// Works with any [`DatabaseBackend`] whose dialect is PostgreSQL, MySQL, or
/// SQLite. Rows are keyed by `(tenant_id, channel, member_id)` and carry an
/// expiry in milliseconds, so a member from one tenant can never be returned for
/// another tenant or channel. Expired rows are pruned lazily on every operation
/// (and by [`Self::purge_expired`]); no background task is needed.
#[derive(Debug)]
pub struct SqlPresenceStore<B: DatabaseBackend> {
    backend: B,
    default_ttl: Duration,
}

impl<B: DatabaseBackend> SqlPresenceStore<B> {
    /// Creates a store whose [`PresenceStore::join`] entries live for
    /// [`DEFAULT_PRESENCE_TTL`].
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            default_ttl: DEFAULT_PRESENCE_TTL,
        }
    }

    /// Sets the TTL applied by [`PresenceStore::join`].
    pub fn with_default_ttl(mut self, ttl: Duration) -> Self {
        self.default_ttl = ttl;
        self
    }

    /// Returns the TTL applied by [`PresenceStore::join`].
    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// Returns the underlying database backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Prunes every expired member and returns how many rows were removed.
    pub async fn purge_expired(&self) -> Result<u64, PresenceError> {
        let dialect = PresenceDialect::from_backend(&self.backend)?;
        let sql = purge_expired_sql(dialect);
        let params = [DbValue::from(now_ms())];
        self.backend
            .execute_params(&sql, &params)
            .await
            .map_err(|err| sql_presence_error("purge_expired", err))
    }

    async fn prune(&self, tenant_id: &str, channel: &str, now: i64) -> Result<(), PresenceError> {
        let dialect = PresenceDialect::from_backend(&self.backend)?;
        let sql = prune_sql(dialect);
        let params = [
            DbValue::from(tenant_id),
            DbValue::from(channel),
            DbValue::from(now),
        ];
        self.backend
            .execute_params(&sql, &params)
            .await
            .map_err(|err| sql_presence_error("prune", err))?;
        Ok(())
    }
}

#[cfg(feature = "postgres")]
impl SqlPresenceStore<rume_data::persistence::PostgresBackend> {
    /// Creates a PostgreSQL-backed presence store from a [`DatabasePool`].
    ///
    /// [`DatabasePool`]: rume_data::persistence::pool::DatabasePool
    pub fn postgres(
        pool: &rume_data::persistence::pool::DatabasePool<rume_data::persistence::PostgresBackend>,
    ) -> Self {
        Self::new(pool.backend().clone())
    }
}

impl<B: DatabaseBackend> PresenceStore for SqlPresenceStore<B> {
    fn join<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member: Member,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let (tenant_id, channel) = presence_key(tenant_id, channel)?;
            let now = now_ms();
            let expires_at = expiry_from(now, self.default_ttl);
            let member_json = encode_member(&member)?;
            let dialect = PresenceDialect::from_backend(&self.backend)?;

            self.prune(&tenant_id, &channel, now).await?;
            let sql = join_sql(dialect);
            let params = [
                DbValue::from(tenant_id.as_str()),
                DbValue::from(channel.as_str()),
                DbValue::from(member.id.as_str()),
                DbValue::from(member_json),
                DbValue::from(expires_at),
            ];
            self.backend
                .execute_params(&sql, &params)
                .await
                .map_err(|err| sql_presence_error("join", err))?;
            Ok(())
        })
    }

    fn leave<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let (tenant_id, channel) = presence_key(tenant_id, channel)?;
            let dialect = PresenceDialect::from_backend(&self.backend)?;
            let sql = leave_sql(dialect);
            let params = [
                DbValue::from(tenant_id.as_str()),
                DbValue::from(channel.as_str()),
                DbValue::from(member_id),
            ];
            self.backend
                .execute_params(&sql, &params)
                .await
                .map_err(|err| sql_presence_error("leave", err))?;
            Ok(())
        })
    }

    fn members<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Member>, PresenceError>> {
        Box::pin(async move {
            let (tenant_id, channel) = presence_key(tenant_id, channel)?;
            let now = now_ms();
            let dialect = PresenceDialect::from_backend(&self.backend)?;

            self.prune(&tenant_id, &channel, now).await?;
            let sql = members_sql(dialect);
            let params = [
                DbValue::from(tenant_id.as_str()),
                DbValue::from(channel.as_str()),
                DbValue::from(now),
            ];
            let rows = self
                .backend
                .fetch_all(&sql, &params)
                .await
                .map_err(|err| sql_presence_error("members", err))?;

            let mut members = Vec::with_capacity(rows.len());
            for row in rows {
                let member_id: String = row
                    .get("member_id")
                    .map_err(|err| sql_presence_error("members", err))?;
                let raw: String = row
                    .get("member_json")
                    .map_err(|err| sql_presence_error("members", err))?;
                match decode_member(&raw) {
                    Some(member) if member.id == member_id => members.push(member),
                    Some(member) => tracing::warn!(
                        stored_id = %member_id,
                        decoded_id = %member.id,
                        "skipping presence member whose stored id does not match its payload"
                    ),
                    None => tracing::warn!(
                        stored_id = %member_id,
                        "skipping malformed presence member payload"
                    ),
                }
            }
            Ok(members)
        })
    }

    fn heartbeat<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let (tenant_id, channel) = presence_key(tenant_id, channel)?;
            let now = now_ms();
            let expires_at = expiry_from(now, ttl);
            let dialect = PresenceDialect::from_backend(&self.backend)?;

            self.prune(&tenant_id, &channel, now).await?;
            let sql = heartbeat_sql(dialect);
            let params = [
                DbValue::from(expires_at),
                DbValue::from(tenant_id.as_str()),
                DbValue::from(channel.as_str()),
                DbValue::from(member_id),
                DbValue::from(now),
            ];
            let updated = self
                .backend
                .execute_params(&sql, &params)
                .await
                .map_err(|err| sql_presence_error("heartbeat", err))?;
            if updated == 0 {
                Err(PresenceError::NotJoined)
            } else {
                Ok(())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rume_data::persistence::migration::Migrator;
    use rume_data::persistence::sqlite::SqliteBackend;
    use rume_foundation::time::{TestClock, scope};
    use serde_json::json;

    use super::*;

    async fn test_store(ttl: Duration) -> SqlPresenceStore<SqliteBackend> {
        let backend = SqliteBackend::in_memory().await.expect("sqlite in-memory");
        Migrator::new()
            .add_migration(presence_migration("sqlite").expect("sqlite presence migration"))
            .run_pending(&backend)
            .await
            .expect("apply presence migration");
        SqlPresenceStore::new(backend).with_default_ttl(ttl)
    }

    fn test_clock() -> Arc<TestClock> {
        Arc::new(TestClock::frozen_at(rume_foundation::time::now()))
    }

    #[tokio::test]
    async fn join_members_and_leave_round_trip() {
        let store = test_store(Duration::from_secs(60)).await;
        store
            .join("acme", "presence-teams.7", Member::new("user-2", json!({})))
            .await
            .expect("join user-2");
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "name": "A" })),
            )
            .await
            .expect("join user-1");

        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members"),
            vec![
                Member::new("user-1", json!({ "name": "A" })),
                Member::new("user-2", json!({})),
            ],
            "members are ordered by id"
        );

        store
            .leave("acme", "presence-teams.7", "user-2")
            .await
            .expect("leave");
        store
            .leave("acme", "presence-teams.7", "user-2")
            .await
            .expect("idempotent leave");
        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-1", json!({ "name": "A" }))]
        );
    }

    #[tokio::test]
    async fn members_expire_after_their_ttl() {
        let clock = test_clock();
        let store = test_store(Duration::from_secs(30)).await;

        scope(clock.clone(), async {
            store
                .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
                .await
                .expect("join");

            clock.advance(Duration::from_secs(29));
            assert_eq!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .len(),
                1,
                "a member is alive until its TTL elapses"
            );

            clock.advance(Duration::from_secs(2));
            assert!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .is_empty(),
                "a member must expire once the clock passes its TTL"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn heartbeat_extends_expiry_and_rejects_expired_members() {
        let clock = test_clock();
        let store = test_store(Duration::from_secs(30)).await;

        scope(clock.clone(), async {
            store
                .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
                .await
                .expect("join");

            clock.advance(Duration::from_secs(20));
            store
                .heartbeat(
                    "acme",
                    "presence-teams.7",
                    "user-1",
                    Duration::from_secs(30),
                )
                .await
                .expect("heartbeat");

            clock.advance(Duration::from_secs(20));
            assert_eq!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .len(),
                1,
                "heartbeat must extend the member beyond the original TTL"
            );

            clock.advance(Duration::from_secs(11));
            assert_eq!(
                store
                    .heartbeat(
                        "acme",
                        "presence-teams.7",
                        "user-1",
                        Duration::from_secs(30),
                    )
                    .await,
                Err(PresenceError::NotJoined)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn members_are_scoped_per_tenant_and_channel() {
        let store = test_store(Duration::from_secs(60)).await;
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "tenant": "acme" })),
            )
            .await
            .expect("join acme");
        store
            .join(
                "other",
                "presence-teams.7",
                Member::new("user-1", json!({ "tenant": "other" })),
            )
            .await
            .expect("join other tenant");
        store
            .join("acme", "presence-teams.8", Member::new("user-3", json!({})))
            .await
            .expect("join other channel");

        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-1", json!({ "tenant": "acme" }))],
            "the same member id in another tenant must not leak"
        );
        assert_eq!(
            store
                .members("other", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-1", json!({ "tenant": "other" }))]
        );
        assert_eq!(
            store
                .members("acme", "presence-teams.8")
                .await
                .expect("members"),
            vec![Member::new("user-3", json!({}))]
        );
    }

    #[tokio::test]
    async fn rejoin_replaces_the_member_payload() {
        let store = test_store(Duration::from_secs(60)).await;
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "version": 1 })),
            )
            .await
            .expect("first join");
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "version": 2 })),
            )
            .await
            .expect("rejoin");

        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-1", json!({ "version": 2 }))]
        );
    }

    #[tokio::test]
    async fn purge_expired_reports_removed_members() {
        let clock = test_clock();
        let store = test_store(Duration::from_secs(5)).await;

        scope(clock.clone(), async {
            store
                .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
                .await
                .expect("join");
            clock.advance(Duration::from_secs(6));
            assert_eq!(store.purge_expired().await.expect("purge"), 1);
            assert_eq!(store.purge_expired().await.expect("second purge"), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn rejects_invalid_tenant_and_non_presence_channels() {
        let store = test_store(Duration::from_secs(60)).await;
        let member = Member::new("user-1", json!({}));

        assert_eq!(
            store
                .join("bad:tenant", "presence-teams.7", member.clone())
                .await,
            Err(PresenceError::InvalidTenant)
        );
        assert_eq!(
            store.join("acme", "private-teams.7", member.clone()).await,
            Err(PresenceError::InvalidChannel)
        );
        assert_eq!(
            store.join("acme", "teams.7", member).await,
            Err(PresenceError::InvalidChannel)
        );
    }

    #[test]
    fn placeholders_follow_the_backend_dialect() {
        assert_eq!(PresenceDialect::Postgres.placeholders(3), "$1, $2, $3");
        assert_eq!(PresenceDialect::Mysql.placeholders(3), "?, ?, ?");
        assert_eq!(PresenceDialect::Sqlite.placeholders(3), "?, ?, ?");
        assert_eq!(PresenceDialect::Postgres.placeholders(0), "");
        assert_eq!(PresenceDialect::Mysql.placeholders(0), "");
        assert_eq!(PresenceDialect::Sqlite.placeholders(0), "");
    }

    #[test]
    fn join_upsert_snapshots_per_dialect() {
        assert_eq!(
            join_sql(PresenceDialect::Postgres),
            "INSERT INTO rume_presence_members (tenant_id, channel, member_id, member_json, expires_at) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (tenant_id, channel, member_id) \
             DO UPDATE SET member_json = excluded.member_json, expires_at = excluded.expires_at"
        );
        assert_eq!(
            join_sql(PresenceDialect::Sqlite),
            "INSERT INTO rume_presence_members (tenant_id, channel, member_id, member_json, expires_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (tenant_id, channel, member_id) \
             DO UPDATE SET member_json = excluded.member_json, expires_at = excluded.expires_at"
        );
        assert_eq!(
            join_sql(PresenceDialect::Mysql),
            "INSERT INTO rume_presence_members (tenant_id, channel, member_id, member_json, expires_at) \
             VALUES (?, ?, ?, ?, ?) AS new \
             ON DUPLICATE KEY UPDATE member_json = new.member_json, expires_at = new.expires_at"
        );
        assert!(
            !join_sql(PresenceDialect::Mysql).contains("ON CONFLICT"),
            "MySQL does not support the postgres/sqlite ON CONFLICT syntax"
        );
    }

    #[test]
    fn statements_are_parameterized_and_dialect_correct() {
        let postgres = join_sql(PresenceDialect::Postgres);
        assert!(postgres.contains("VALUES ($1, $2, $3, $4, $5)"));
        assert!(postgres.contains("ON CONFLICT (tenant_id, channel, member_id)"));

        let sqlite = join_sql(PresenceDialect::Sqlite);
        assert!(sqlite.contains("VALUES (?, ?, ?, ?, ?)"));
        assert!(members_sql(PresenceDialect::Sqlite).contains("expires_at > ?"));
        assert!(heartbeat_sql(PresenceDialect::Postgres).contains("expires_at = $1"));
        assert!(prune_sql(PresenceDialect::Postgres).contains("expires_at <= $3"));
        assert!(leave_sql(PresenceDialect::Sqlite).contains("member_id = ?"));
        assert!(purge_expired_sql(PresenceDialect::Sqlite).contains("expires_at <= ?"));

        let mysql = PresenceDialect::Mysql;
        assert!(members_sql(mysql).contains("expires_at > ?"));
        assert!(heartbeat_sql(mysql).contains("expires_at = ?"));
        assert!(prune_sql(mysql).contains("expires_at <= ?"));
        assert!(leave_sql(mysql).contains("member_id = ?"));
        assert!(purge_expired_sql(mysql).contains("expires_at <= ?"));
        for sql in [
            join_sql(mysql),
            prune_sql(mysql),
            leave_sql(mysql),
            members_sql(mysql),
            heartbeat_sql(mysql),
            purge_expired_sql(mysql),
        ] {
            assert!(
                sql.contains('?'),
                "every MySQL statement must bind parameters: {sql}"
            );
            assert!(
                !sql.contains('\''),
                "MySQL statements must not inline values: {sql}"
            );
        }
    }

    #[test]
    fn migration_is_registered_for_sql_dialects_only() {
        let sqlite = presence_migration("sqlite").expect("sqlite migration");
        let postgres = presence_migration("postgres").expect("postgres migration");
        let mysql = presence_migration("mysql").expect("mysql migration");
        assert_eq!(sqlite.id, RUME_PRESENCE_MIGRATION_ID);
        assert_eq!(postgres.id, RUME_PRESENCE_MIGRATION_ID);
        assert_eq!(mysql.id, RUME_PRESENCE_MIGRATION_ID);
        assert!(
            sqlite
                .up_sql
                .as_deref()
                .expect("up sql")
                .contains("rume_presence_members")
        );
        assert!(
            mysql
                .up_sql
                .as_deref()
                .expect("mysql up sql")
                .contains("ENGINE=InnoDB"),
            "MySQL must use its own table DDL"
        );
        assert!(sqlite.down_sql.as_deref().is_some());
        assert!(mysql.down_sql.as_deref().is_some());
        assert!(presence_migration("oracle").is_none());
    }
}
