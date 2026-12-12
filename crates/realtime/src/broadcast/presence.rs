//! Presence tracking for presence channels.
//!
//! A [`PresenceStore`] tracks the members of a presence channel with a
//! time-to-live. Members expire unless the connection keeps them alive with
//! [`PresenceStore::heartbeat`], so a dropped connection eventually disappears
//! without a background sweeper.
//!
//! Every operation takes an explicit `tenant_id`: presence channels are always
//! interpreted inside an authenticated tenant, and members must never leak
//! across tenants even when two tenants use the same channel name.
//!
//! Time is read through each store's injected [`Clock`](rume_foundation::time::Clock),
//! so tests inject a
//! [`TestClock`](rume_foundation::time::TestClock) and advance it instead of
//! sleeping.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use parking_lot::RwLock;
use rume_foundation::error::AppError;
use rume_foundation::time::{Clock, SystemClock};
use rume_messaging::events::BoxFuture;
use thiserror::Error;

#[cfg(feature = "redis")]
use std::collections::BTreeMap;

#[cfg(feature = "redis")]
use rume_data::redis::{RedisConnection, RedisNamespace, RedisPool};

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::registry::Member;
use crate::realtime::hub::RealtimeHub;

mod connections;
mod sql;

pub use connections::{
    ConnectionKey, DEFAULT_PRESENCE_LEAVE_CAPACITY, PresenceCleanupService, PresenceConnections,
    PresenceMembership, PresenceReleaseGuard,
};
pub use sql::{RUME_PRESENCE_MIGRATION_ID, SqlPresenceStore, migrations, presence_migration};

/// Default presence time-to-live used by [`InMemoryPresenceStore::default`].
pub const DEFAULT_PRESENCE_TTL: Duration = Duration::from_secs(60);

/// Errors returned by presence stores and presence broadcasts.
///
/// Backend failures are collapsed into [`PresenceError::Backend`] and
/// [`PresenceError::Unavailable`]; raw transport errors are logged server-side
/// and never carried in this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PresenceError {
    /// The tenant identifier is empty or contains reserved characters.
    #[error("invalid tenant identifier")]
    InvalidTenant,
    /// The channel is not a valid presence channel wire name.
    #[error("invalid presence channel")]
    InvalidChannel,
    /// The member is not joined (or already expired), so it cannot heartbeat.
    #[error("presence member is not joined")]
    NotJoined,
    /// No presence store is configured or the store is shutting down.
    #[error("presence store is unavailable")]
    Unavailable,
    /// A backend operation failed.
    #[error("presence store operation failed")]
    Backend,
}

impl IntoResponse for PresenceError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidTenant | Self::InvalidChannel | Self::NotJoined => {
                AppError::bad_request(self.to_string()).into_response()
            }
            Self::Unavailable => AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "PRESENCE_UNAVAILABLE",
                message: "presence is temporarily unavailable".to_string(),
            }
            .into_response(),
            Self::Backend => AppError::internal("presence operation failed").into_response(),
        }
    }
}

/// Tracks presence members for a channel with heartbeat-based expiry.
///
/// `channel` is always the **wire name** of a presence channel, e.g.
/// `presence-teams.7`. Implementations must scope entries by both `tenant_id`
/// and `channel`.
pub trait PresenceStore: Send + Sync + 'static {
    /// Joins `member` to the presence channel, starting its TTL.
    fn join<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member: Member,
    ) -> BoxFuture<'a, Result<(), PresenceError>>;

    /// Removes `member_id` from the presence channel (idempotent).
    fn leave<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PresenceError>>;

    /// Returns the unexpired members of the presence channel, ordered by ID.
    fn members<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Member>, PresenceError>>;

    /// Extends the TTL of a joined member.
    fn heartbeat<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), PresenceError>>;
}

#[derive(Debug)]
struct PresenceEntry {
    member: Member,
    expires_at_ms: i64,
}

/// Single-instance in-memory [`PresenceStore`] with lazy expiry.
///
/// Expired members are pruned when a channel is read or heartbeats, and by
/// [`InMemoryPresenceStore::purge_expired`]. No background task is needed.
#[derive(Debug)]
pub struct InMemoryPresenceStore {
    default_ttl: Duration,
    channels: RwLock<HashMap<(String, String), HashMap<String, PresenceEntry>>>,
    clock: Arc<dyn Clock>,
}

impl Default for InMemoryPresenceStore {
    fn default() -> Self {
        Self::new(DEFAULT_PRESENCE_TTL)
    }
}

impl InMemoryPresenceStore {
    /// Creates a store whose [`PresenceStore::join`] entries live for `default_ttl`.
    pub fn new(default_ttl: Duration) -> Self {
        Self {
            default_ttl,
            channels: RwLock::new(HashMap::new()),
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` for member expiry instead of the system clock.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns the TTL applied by [`PresenceStore::join`].
    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// Joins a member with an explicit TTL instead of the store default.
    pub async fn join_with_ttl(
        &self,
        tenant_id: &str,
        channel: &str,
        member: Member,
        ttl: Duration,
    ) -> Result<(), PresenceError> {
        let key = presence_key(tenant_id, channel)?;
        let expires_at_ms = expiry_ms(&*self.clock, ttl);
        self.channels.write().entry(key).or_default().insert(
            member.id.clone(),
            PresenceEntry {
                member,
                expires_at_ms,
            },
        );
        Ok(())
    }

    /// Prunes every expired member and returns how many were removed.
    pub fn purge_expired(&self) -> usize {
        let now = now_ms(&*self.clock);
        let mut channels = self.channels.write();
        let mut removed = 0usize;
        channels.retain(|_, entries| {
            let before = entries.len();
            entries.retain(|_, entry| entry.expires_at_ms > now);
            removed += before - entries.len();
            !entries.is_empty()
        });
        removed
    }
}

impl PresenceStore for InMemoryPresenceStore {
    fn join<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member: Member,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            self.join_with_ttl(tenant_id, channel, member, self.default_ttl)
                .await
        })
    }

    fn leave<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let key = presence_key(tenant_id, channel)?;
            let mut channels = self.channels.write();
            if let Some(entries) = channels.get_mut(&key) {
                entries.remove(member_id);
                if entries.is_empty() {
                    channels.remove(&key);
                }
            }
            Ok(())
        })
    }

    fn members<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Member>, PresenceError>> {
        Box::pin(async move {
            let key = presence_key(tenant_id, channel)?;
            let now = now_ms(&*self.clock);
            let mut channels = self.channels.write();
            let (mut members, empty) = match channels.get_mut(&key) {
                Some(entries) => {
                    entries.retain(|_, entry| entry.expires_at_ms > now);
                    let members = entries.values().map(|entry| entry.member.clone()).collect();
                    (members, entries.is_empty())
                }
                None => (Vec::new(), false),
            };
            if empty {
                channels.remove(&key);
            }
            // Why: deterministic output keeps presence snapshots stable across
            // instances and makes multi-instance reconciliation testable.
            members.sort_by(|a: &Member, b: &Member| a.id.cmp(&b.id));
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
            let key = presence_key(tenant_id, channel)?;
            let now = now_ms(&*self.clock);
            let expires_at_ms = expiry_ms(&*self.clock, ttl);
            let mut channels = self.channels.write();
            let Some(entries) = channels.get_mut(&key) else {
                return Err(PresenceError::NotJoined);
            };
            match entries.get_mut(member_id) {
                Some(entry) if entry.expires_at_ms > now => {
                    entry.expires_at_ms = expires_at_ms;
                    Ok(())
                }
                _ => {
                    entries.remove(member_id);
                    let empty = entries.is_empty();
                    if empty {
                        channels.remove(&key);
                    }
                    Err(PresenceError::NotJoined)
                }
            }
        })
    }
}

/// Default key prefix for [`RedisPresenceStore`].
#[cfg(feature = "redis")]
pub const REDIS_PRESENCE_KEY_PREFIX: &str = "rume:presence:";

/// Multi-instance [`PresenceStore`] backed by Redis sorted sets.
///
/// Each `(tenant, channel)` pair owns one sorted set: the member is the
/// JSON-encoded [`Member`] and the score is its expiry in milliseconds since the
/// Unix epoch. Expired entries are pruned on every read, and the key TTL tracks
/// the newest member expiry so idle channels disappear without a sweeper.
///
/// Every command for a channel targets the same key, so no Redis Cluster hash
/// tag is required. Key TTL maintenance uses the Redis 7 `PEXPIREAT NX/GT`
/// options.
#[cfg(feature = "redis")]
#[derive(Clone)]
pub struct RedisPresenceStore {
    pool: RedisPool,
    namespace: RedisNamespace,
    default_ttl: Duration,
    clock: Arc<dyn Clock>,
}

#[cfg(feature = "redis")]
impl std::fmt::Debug for RedisPresenceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisPresenceStore")
            .field("namespace", &self.namespace)
            .field("default_ttl", &self.default_ttl)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "redis")]
impl RedisPresenceStore {
    /// Creates a store from a [`RedisPool`].
    pub fn new(pool: RedisPool) -> Self {
        Self {
            pool,
            namespace: RedisNamespace::new(REDIS_PRESENCE_KEY_PREFIX)
                .expect("the built-in presence namespace is valid"),
            default_ttl: DEFAULT_PRESENCE_TTL,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` for member expiry instead of the system clock.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Sets the TTL applied by [`PresenceStore::join`].
    pub fn with_default_ttl(mut self, ttl: Duration) -> Self {
        self.default_ttl = ttl;
        self
    }

    /// Configures a custom key namespace.
    pub fn with_namespace(mut self, namespace: RedisNamespace) -> Self {
        self.namespace = namespace;
        self
    }

    /// Configures a custom key prefix.
    ///
    /// Invalid prefixes return an error instead of silently keeping the default.
    pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, PresenceError> {
        self.namespace = RedisNamespace::from_prefixed(prefix).map_err(|err| {
            tracing::error!(error = %err, "invalid presence redis prefix");
            PresenceError::Backend
        })?;
        Ok(self)
    }

    /// Returns the TTL applied by [`PresenceStore::join`].
    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// Returns the key namespace used by this store.
    pub fn namespace(&self) -> &RedisNamespace {
        &self.namespace
    }

    fn key(&self, tenant_id: &str, channel: &str) -> Result<String, PresenceError> {
        redis_presence_key(&self.namespace, tenant_id, channel)
    }

    async fn connection(&self) -> Result<RedisConnection, PresenceError> {
        self.pool.get().await.map_err(|err| {
            tracing::error!(error = %err, "failed to acquire redis presence connection");
            PresenceError::Unavailable
        })
    }

    /// Prunes expired entries and returns the remaining `(member JSON, score)` pairs.
    async fn live_entries(&self, key: &str, now: i64) -> Result<Vec<(String, f64)>, PresenceError> {
        let mut conn = self.connection().await?;
        let mut pipe = redis::pipe();
        pipe.atomic()
            .cmd("ZREMRANGEBYSCORE")
            .arg(key)
            .arg("-inf")
            .arg(now)
            .cmd("ZRANGE")
            .arg(key)
            .arg(0)
            .arg(-1)
            .arg("WITHSCORES");
        let (_pruned, entries): (i64, Vec<(String, f64)>) = pipe
            .query_async(&mut *conn)
            .await
            .map_err(|err| redis_presence_error("read", err))?;
        Ok(entries)
    }
}

#[cfg(feature = "redis")]
impl PresenceStore for RedisPresenceStore {
    fn join<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member: Member,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let key = self.key(tenant_id, channel)?;
            let now = now_ms(&*self.clock);
            let expiry = expiry_at_ms(now, self.default_ttl);
            let payload = encode_member(&member)?;
            // Why: prune expired entries and read the live payloads first, so a
            // re-join with an updated payload can drop the superseded entries
            // instead of leaving them to TTL expiry.
            let entries = self.live_entries(&key, now).await?;
            let superseded: Vec<String> = payloads_for_member(&entries, &member.id)
                .into_iter()
                .filter(|raw| raw != &payload)
                .collect();
            let mut conn = self.connection().await?;
            let mut pipe = redis::pipe();
            pipe.atomic();
            if !superseded.is_empty() {
                pipe.cmd("ZREM").arg(&key).arg(superseded);
            }
            pipe.cmd("ZADD")
                .arg(&key)
                .arg(expiry)
                .arg(&payload)
                .cmd("PEXPIREAT")
                .arg(&key)
                .arg(expiry)
                .arg("NX")
                .cmd("PEXPIREAT")
                .arg(&key)
                .arg(expiry)
                .arg("GT");
            let _: redis::Value = pipe
                .query_async(&mut *conn)
                .await
                .map_err(|err| redis_presence_error("join", err))?;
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
            let key = self.key(tenant_id, channel)?;
            let entries = self.live_entries(&key, now_ms(&*self.clock)).await?;
            let payloads = payloads_for_member(&entries, member_id);
            if payloads.is_empty() {
                return Ok(());
            }
            let mut conn = self.connection().await?;
            let mut pipe = redis::pipe();
            pipe.atomic().cmd("ZREM").arg(&key).arg(payloads.as_slice());
            let _: (i64,) = pipe
                .query_async(&mut *conn)
                .await
                .map_err(|err| redis_presence_error("leave", err))?;
            Ok(())
        })
    }

    fn members<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Member>, PresenceError>> {
        Box::pin(async move {
            let key = self.key(tenant_id, channel)?;
            let now = now_ms(&*self.clock);
            let entries = self.live_entries(&key, now).await?;
            Ok(members_from_scores(entries, now))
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
            let key = self.key(tenant_id, channel)?;
            let now = now_ms(&*self.clock);
            let expiry = expiry_at_ms(now, ttl);
            let entries = self.live_entries(&key, now).await?;
            let Some(payload) = find_member_payload(&entries, member_id).map(str::to_string) else {
                return Err(PresenceError::NotJoined);
            };
            let mut conn = self.connection().await?;
            // Why: `XX` makes the update a no-op if the member left between the
            // read and this pipeline; `ZSCORE` then reports `NotJoined` instead
            // of resurrecting it.
            let mut pipe = redis::pipe();
            pipe.atomic()
                .cmd("ZADD")
                .arg(&key)
                .arg("XX")
                .arg(expiry)
                .arg(&payload)
                .cmd("ZSCORE")
                .arg(&key)
                .arg(&payload)
                .cmd("PEXPIREAT")
                .arg(&key)
                .arg(expiry)
                .arg("NX")
                .cmd("PEXPIREAT")
                .arg(&key)
                .arg(expiry)
                .arg("GT");
            let (_added, score, _nx, _gt): (i64, Option<f64>, i64, i64) = pipe
                .query_async(&mut *conn)
                .await
                .map_err(|err| redis_presence_error("heartbeat", err))?;
            if score.is_some() {
                Ok(())
            } else {
                Err(PresenceError::NotJoined)
            }
        })
    }
}

#[cfg(feature = "redis")]
fn redis_presence_key(
    namespace: &RedisNamespace,
    tenant_id: &str,
    channel: &str,
) -> Result<String, PresenceError> {
    let (tenant, channel) = presence_key(tenant_id, channel)?;
    Ok(namespace.plain(&format!("{tenant}:{channel}")))
}

#[cfg(feature = "redis")]
fn redis_ttl_ms(ttl: Duration) -> i64 {
    // Why: `PEXPIREAT key <now>` deletes the key, so sub-millisecond TTLs are
    // clamped to one millisecond instead of expiring the whole channel.
    i64::try_from(ttl.as_millis().max(1)).unwrap_or(i64::MAX)
}

#[cfg(feature = "redis")]
fn expiry_at_ms(now: i64, ttl: Duration) -> i64 {
    now.saturating_add(redis_ttl_ms(ttl))
}

#[cfg(feature = "redis")]
fn score_to_expiry_ms(score: f64) -> Option<i64> {
    // Why: Redis scores are f64; reject non-finite values instead of casting
    // them into a meaningless (and potentially immortal) expiry.
    score.is_finite().then_some(score as i64)
}

fn encode_member(member: &Member) -> Result<String, PresenceError> {
    serde_json::to_string(member).map_err(|err| {
        tracing::error!(error = %err, "failed to serialize presence member");
        PresenceError::Backend
    })
}

fn decode_member(raw: &str) -> Option<Member> {
    serde_json::from_str(raw).ok()
}

#[cfg(feature = "redis")]
fn members_from_scores(entries: Vec<(String, f64)>, now: i64) -> Vec<Member> {
    // Why: a BTreeMap keyed by ID both deduplicates re-joins (the highest score
    // wins because entries arrive in score order) and yields deterministic
    // ID-ordered snapshots.
    let mut members = BTreeMap::new();
    for (raw, score) in entries {
        let Some(expiry) = score_to_expiry_ms(score) else {
            continue;
        };
        if expiry <= now {
            continue;
        }
        if let Some(member) = decode_member(&raw) {
            members.insert(member.id.clone(), member);
        }
    }
    members.into_values().collect()
}

#[cfg(feature = "redis")]
fn find_member_payload<'a>(entries: &'a [(String, f64)], member_id: &str) -> Option<&'a str> {
    // Why: entries arrive in ascending score order and a re-join leaves the old
    // payload behind with a lower score. Scanning forward would heartbeat the
    // stale payload and resurrect old metadata; the newest score is last.
    entries.iter().rev().find_map(|(raw, _)| {
        decode_member(raw)
            .filter(|member| member.id == member_id)
            .map(|_| raw.as_str())
    })
}

#[cfg(feature = "redis")]
fn payloads_for_member(entries: &[(String, f64)], member_id: &str) -> Vec<String> {
    entries
        .iter()
        .filter(|(raw, _)| decode_member(raw).is_some_and(|member| member.id == member_id))
        .map(|(raw, _)| raw.clone())
        .collect()
}

#[cfg(feature = "redis")]
fn redis_presence_error(operation: &'static str, err: redis::RedisError) -> PresenceError {
    // Why: Redis errors can embed connection details or credentials; log them
    // server-side and return the opaque typed error.
    tracing::error!(error = %err, operation, "redis presence operation failed");
    PresenceError::Backend
}

fn now_ms(clock: &dyn Clock) -> i64 {
    clock.now().timestamp_millis()
}

fn expiry_ms(clock: &dyn Clock, ttl: Duration) -> i64 {
    let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
    now_ms(clock).saturating_add(ttl_ms)
}

fn presence_key(tenant_id: &str, channel: &str) -> Result<(String, String), PresenceError> {
    RealtimeHub::validate_segment("tenant_id", tenant_id).map_err(|err| {
        tracing::debug!(error = %err, "invalid presence tenant id");
        PresenceError::InvalidTenant
    })?;
    let channel = Channel::parse_wire_name(channel).map_err(|err| {
        tracing::debug!(error = %err, "invalid presence channel name");
        PresenceError::InvalidChannel
    })?;
    if channel.kind() != ChannelKind::Presence {
        return Err(PresenceError::InvalidChannel);
    }
    Ok((tenant_id.to_string(), channel.wire_name()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rume_foundation::time::TestClock;
    use serde_json::json;

    use super::*;

    fn test_clock() -> Arc<TestClock> {
        Arc::new(TestClock::frozen_at(rume_foundation::time::now()))
    }

    #[tokio::test]
    async fn members_are_scoped_per_tenant_and_channel() {
        let store = InMemoryPresenceStore::default();
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "name": "A" })),
            )
            .await
            .expect("join acme");
        store
            .join(
                "other",
                "presence-teams.7",
                Member::new("user-2", json!({ "name": "B" })),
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
            vec![Member::new("user-1", json!({ "name": "A" }))]
        );
        assert_eq!(
            store
                .members("other", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-2", json!({ "name": "B" }))]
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
    async fn members_expire_after_their_ttl() {
        let clock = test_clock();
        let store = InMemoryPresenceStore::new(Duration::from_secs(30)).with_clock(clock.clone());

        store
            .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
            .await
            .expect("join");
        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members")
                .len(),
            1
        );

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
    }

    #[tokio::test]
    async fn heartbeat_extends_expiry_and_rejects_expired_members() {
        let clock = test_clock();
        let store = InMemoryPresenceStore::new(Duration::from_secs(30)).with_clock(clock.clone());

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
    }

    #[tokio::test]
    async fn leave_is_idempotent_and_purges_empty_channels() {
        let store = InMemoryPresenceStore::default();
        store
            .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
            .await
            .expect("join");
        store
            .leave("acme", "presence-teams.7", "user-1")
            .await
            .expect("leave");
        store
            .leave("acme", "presence-teams.7", "user-1")
            .await
            .expect("idempotent leave");
        assert!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn purge_expired_reports_removed_members() {
        let clock = test_clock();
        let store = InMemoryPresenceStore::new(Duration::from_secs(5)).with_clock(clock.clone());

        store
            .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
            .await
            .expect("join");
        clock.advance(Duration::from_secs(6));
        assert_eq!(store.purge_expired(), 1);
        assert_eq!(store.purge_expired(), 0);
    }

    #[tokio::test]
    async fn rejects_invalid_tenant_and_non_presence_channels() {
        let store = InMemoryPresenceStore::default();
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
}

#[cfg(all(test, feature = "redis"))]
mod redis_tests {
    use serde_json::json;

    use super::*;

    fn default_namespace() -> RedisNamespace {
        RedisNamespace::new(REDIS_PRESENCE_KEY_PREFIX).expect("default namespace")
    }

    #[test]
    fn keys_are_scoped_by_tenant_and_channel() {
        let key = redis_presence_key(&default_namespace(), "acme", "presence-teams.7")
            .expect("valid key");
        assert_eq!(key, "rume:presence:acme:presence-teams.7");
        assert_ne!(
            key,
            redis_presence_key(&default_namespace(), "other", "presence-teams.7")
                .expect("other tenant")
        );
        assert_ne!(
            key,
            redis_presence_key(&default_namespace(), "acme", "presence-teams.8")
                .expect("other channel")
        );
    }

    #[test]
    fn keys_reject_invalid_tenants_and_non_presence_channels() {
        assert_eq!(
            redis_presence_key(&default_namespace(), "bad:tenant", "presence-teams.7"),
            Err(PresenceError::InvalidTenant)
        );
        assert_eq!(
            redis_presence_key(&default_namespace(), "acme", "private-teams.7"),
            Err(PresenceError::InvalidChannel)
        );
    }

    #[test]
    fn try_with_prefix_rejects_invalid_prefixes_instead_of_falling_back() {
        let pool = RedisPool::from_url("redis://127.0.0.1:6379").expect("pool");
        for bad in ["", ":", "a{b", "a}b", "{}"] {
            assert!(
                RedisPresenceStore::new(pool.clone())
                    .try_with_prefix(bad)
                    .is_err(),
                "prefix {bad:?} must be rejected"
            );
        }
        let custom = RedisPresenceStore::new(pool)
            .try_with_prefix("custom:presence:")
            .expect("valid prefix");
        assert_eq!(custom.namespace().prefix(), "custom:presence");
    }

    #[test]
    fn member_payloads_round_trip_and_reject_malformed_json() {
        let member = Member::new("user-1", json!({ "name": "A" }));
        let raw = encode_member(&member).expect("encode");
        assert_eq!(decode_member(&raw), Some(member));
        assert_eq!(decode_member("not-json"), None);
        assert_eq!(
            decode_member(r#"{"info":{}}"#),
            None,
            "a member payload without an id must be ignored"
        );
    }

    #[test]
    fn scores_parse_to_millisecond_expiries() {
        assert_eq!(
            score_to_expiry_ms(1_700_000_000_000.0),
            Some(1_700_000_000_000)
        );
        assert_eq!(score_to_expiry_ms(f64::NAN), None);
        assert_eq!(score_to_expiry_ms(f64::INFINITY), None);
        assert_eq!(score_to_expiry_ms(f64::NEG_INFINITY), None);
    }

    #[test]
    fn ttl_is_clamped_to_at_least_one_millisecond() {
        assert_eq!(redis_ttl_ms(Duration::ZERO), 1);
        assert_eq!(redis_ttl_ms(Duration::from_micros(500)), 1);
        assert_eq!(redis_ttl_ms(Duration::from_millis(250)), 250);
        assert_eq!(expiry_at_ms(1_000, Duration::from_millis(500)), 1_500);
        assert_eq!(expiry_at_ms(i64::MAX, Duration::from_secs(1)), i64::MAX);
    }

    #[test]
    fn member_snapshots_prune_expired_dedupe_and_sort_by_id() {
        let now = 1_000;
        let live_b = encode_member(&Member::new("b", json!({ "v": 2 }))).expect("b");
        let live_a = encode_member(&Member::new("a", json!({ "v": 1 }))).expect("a");
        let newer_a = encode_member(&Member::new("a", json!({ "v": 3 }))).expect("newer a");
        let expired = encode_member(&Member::new("c", json!({}))).expect("expired");
        let entries = vec![
            (live_b, 1_500.0),
            (expired, 999.0),
            (live_a, 1_100.0),
            (newer_a, 2_000.0),
            ("not-json".to_string(), 2_000.0),
        ];

        assert_eq!(
            members_from_scores(entries, now),
            vec![
                Member::new("a", json!({ "v": 3 })),
                Member::new("b", json!({ "v": 2 })),
            ]
        );
    }

    #[test]
    fn member_lookup_decodes_the_id_from_the_payload() {
        let one = encode_member(&Member::new("user-1", json!({}))).expect("one");
        let two = encode_member(&Member::new("user-2", json!({}))).expect("two");
        let entries = vec![(one.clone(), 10.0), (two.clone(), 20.0)];

        assert_eq!(find_member_payload(&entries, "user-2"), Some(two.as_str()));
        assert_eq!(find_member_payload(&entries, "missing"), None);
        assert_eq!(payloads_for_member(&entries, "user-1"), vec![one]);
        assert!(payloads_for_member(&entries, "missing").is_empty());
    }

    #[test]
    fn member_lookup_prefers_the_newest_rejoin_payload() {
        // A re-join leaves the previous payload in the sorted set with a lower
        // score; the heartbeat must extend the newest one.
        let stale = encode_member(&Member::new("user-1", json!({ "v": 1 }))).expect("stale");
        let fresh = encode_member(&Member::new("user-1", json!({ "v": 2 }))).expect("fresh");
        let entries = vec![(stale, 10.0), (fresh.clone(), 20.0)];

        assert_eq!(
            find_member_payload(&entries, "user-1"),
            Some(fresh.as_str())
        );
    }
}
