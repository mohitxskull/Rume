//! Shared Redis pooling, keyspace, and lease primitives.
//!
//! Every Redis consumer in the workspace is expected to route through these types so
//! connection pooling, Cluster hash tags, and Lua-safe TTL arithmetic are defined once.
//! `deadpool-redis` stays an implementation detail of this module.

use std::fmt::Debug;
use std::ops::{Deref, DerefMut};
use std::time::Duration;

use deadpool_redis::Pool;
use thiserror::Error;

/// Largest integer a Lua number can represent exactly (`2^53`).
pub const MAX_SAFE_LUA_INT: u64 = 1 << 53;

/// Upper bound for lease TTLs (one year), matching the coordination lease fallback.
///
/// One year in milliseconds is far below `2^53` even when added to a current epoch
/// timestamp, so Lua scripts that compute `now_ms + ttl_ms` never lose precision.
pub const MAX_LEASE_TTL_MS: u64 = 365 * 24 * 60 * 60 * 1_000;

/// Errors produced while building or using shared Redis primitives.
#[derive(Debug, Error)]
pub enum RedisError {
    /// The underlying connection pool could not be created or checked out.
    #[error("redis pool error: {0}")]
    Pool(String),
    /// A namespace prefix was empty or contained reserved characters.
    #[error("invalid redis namespace: {0}")]
    Namespace(String),
    /// A lease TTL was zero or otherwise invalid.
    #[error("invalid lease ttl: {0}")]
    LeaseTtl(String),
}

/// Shared Redis connection pool.
///
/// Wraps `deadpool_redis::Pool` so downstream crates never expose the concrete pool
/// type in their public APIs. [`RedisPool::into_inner`] is the escape hatch for code
/// that still needs the raw pool (for example test harnesses).
#[derive(Clone)]
pub struct RedisPool {
    inner: Pool,
}

impl Debug for RedisPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisPool").finish_non_exhaustive()
    }
}

impl RedisPool {
    /// Wraps an existing `deadpool_redis::Pool`.
    pub fn new(inner: Pool) -> Self {
        Self { inner }
    }

    /// Creates a pool from a Redis connection URL (for example `redis://127.0.0.1:6379`).
    pub fn from_url(url: &str) -> Result<Self, RedisError> {
        let config = deadpool_redis::Config::from_url(url);
        let pool = config
            .create_pool(Some(deadpool_redis::Runtime::Tokio1))
            .map_err(|e| RedisError::Pool(format!("failed to create redis pool: {e}")))?;
        Ok(Self { inner: pool })
    }

    /// Checks out a connection from the pool.
    pub async fn get(&self) -> Result<RedisConnection, RedisError> {
        self.inner
            .get()
            .await
            .map(RedisConnection)
            .map_err(|e| RedisError::Pool(e.to_string()))
    }

    /// Consumes the wrapper and returns the raw pool.
    pub fn into_inner(self) -> Pool {
        self.inner
    }
}

impl From<Pool> for RedisPool {
    fn from(inner: Pool) -> Self {
        Self { inner }
    }
}

impl From<RedisPool> for Pool {
    fn from(pool: RedisPool) -> Self {
        pool.inner
    }
}

/// A checked-out Redis connection that hides the `deadpool-redis` type.
pub struct RedisConnection(deadpool_redis::Connection);

impl Debug for RedisConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisConnection").finish_non_exhaustive()
    }
}

impl Deref for RedisConnection {
    type Target = redis::aio::MultiplexedConnection;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for RedisConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl redis::aio::ConnectionLike for RedisConnection {
    fn req_packed_command<'a>(
        &'a mut self,
        cmd: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        redis::aio::ConnectionLike::req_packed_command(&mut self.0, cmd)
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        redis::aio::ConnectionLike::req_packed_commands(&mut self.0, pipeline, offset, count)
    }

    fn get_db(&self) -> i64 {
        redis::aio::ConnectionLike::get_db(&self.0)
    }
}

/// Selects which Cluster hash tag a [`RedisNamespace`] key uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashTagMode {
    /// Tag is the namespace alone: `{ns}:sub:id`.
    NamespaceScoped,
    /// Tag is the namespace plus an entity, length-prefixed:
    /// `{len:ns:len:entity}:suffix`.
    EntityScoped,
}

/// Validated Redis key namespace that produces collision-free, Cluster-safe keys.
///
/// Hash-tagged helpers ([`RedisNamespace::member`], [`RedisNamespace::namespace_scoped`],
/// [`RedisNamespace::entity_scoped`], [`RedisNamespace::tagged`]) place the namespace (or
/// a length-prefixed namespace/entity pair) inside `{...}`, so multi-key scripts stay on
/// one Redis Cluster slot. Segments placed inside a hash tag are length-prefixed or
/// escaped so distinct inputs can never produce the same key. [`RedisNamespace::plain`]
/// preserves untagged historical key formats for single-key commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedisNamespace {
    prefix: String,
    hash_tag: HashTagMode,
}

impl RedisNamespace {
    /// Validates and creates a namespace.
    ///
    /// The prefix is trimmed of a trailing `:` and must be non-empty and free of
    /// `{`/`}` (which would terminate the Cluster hash tag early).
    pub fn new(prefix: impl Into<String>) -> Result<Self, RedisError> {
        let raw = prefix.into();
        let trimmed = raw.trim_end_matches(':');
        if trimmed.is_empty() {
            return Err(RedisError::Namespace(
                "namespace prefix must not be empty".into(),
            ));
        }
        if trimmed.contains('{') || trimmed.contains('}') {
            return Err(RedisError::Namespace(
                "namespace prefix must not contain '{' or '}'".into(),
            ));
        }
        Ok(Self {
            prefix: trimmed.to_string(),
            hash_tag: HashTagMode::NamespaceScoped,
        })
    }

    /// Creates a namespace from an existing key prefix.
    ///
    /// When the prefix already contains a non-empty `{tag}`, the prefix must be
    /// exactly `{tag}` or `{tag}:` and that tag becomes the namespace, so legacy
    /// `{rume:cache}:`-style prefixes keep their exact key format. Text outside
    /// the tag is rejected instead of silently dropped. Without a tag, a
    /// trailing `:` is trimmed and the remainder validated.
    pub fn from_prefixed(prefix: impl Into<String>) -> Result<Self, RedisError> {
        let raw = prefix.into();
        if let Some(open) = raw.find('{')
            && let Some(close_rel) = raw[open + 1..].find('}')
            && close_rel > 0
        {
            let close = open + 1 + close_rel;
            let tag = &raw[open + 1..close];
            let rest = &raw[close + 1..];
            if !raw[..open].is_empty() || !(rest.is_empty() || rest == ":") {
                return Err(RedisError::Namespace(
                    "prefixed Redis namespace must be exactly '{tag}' or '{tag}:'".into(),
                ));
            }
            return Self::new(tag);
        }
        Self::new(raw)
    }

    /// Selects the default hash-tag mode used by [`RedisNamespace::key`].
    pub fn with_hash_tag_mode(mut self, mode: HashTagMode) -> Self {
        self.hash_tag = mode;
        self
    }

    /// Returns the validated namespace prefix (without a trailing `:`).
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// Returns the configured default hash-tag mode.
    pub fn hash_tag_mode(&self) -> HashTagMode {
        self.hash_tag
    }

    /// Formats a plain member key: `{ns}:id`.
    pub fn member(&self, id: &str) -> String {
        format!("{{{}}}:{}", self.prefix, id)
    }

    /// Formats an untagged key: `{ns}:{suffix}`.
    ///
    /// Use for single-key commands whose historical key format must be preserved;
    /// the namespace still validates the prefix but no Cluster hash tag is emitted.
    pub fn plain(&self, suffix: &str) -> String {
        format!("{}:{}", self.prefix, suffix)
    }

    /// Formats a key whose member is itself the Cluster hash tag: `{ns}:{member}`.
    ///
    /// `member` is escaped so `{`, `}` and `%` cannot terminate the hash tag early,
    /// while ordinary members keep their exact historical key.
    pub fn tagged(&self, member: &str) -> String {
        format!("{}:{{{}}}", self.prefix, escape_tag_segment(member))
    }

    /// Formats a namespace-scoped key: `{ns}:sub:id`.
    ///
    /// `sub` is escaped so a colon inside it cannot alias a different
    /// `(sub, id)` split; `id` is the final segment and may be arbitrary.
    pub fn namespace_scoped(&self, sub: &str, id: &str) -> String {
        format!("{{{}}}:{}:{}", self.prefix, escape_segment(sub), id)
    }

    /// Formats an entity-scoped key: `{len:ns:len:entity}:suffix`.
    ///
    /// Both `ns` and `entity` are length-prefixed inside the hash tag, which makes
    /// the tag injective for arbitrary entity names; `suffix` is the final segment.
    pub fn entity_scoped(&self, entity: &str, suffix: &str) -> String {
        let entity = escape_tag_segment(entity);
        format!(
            "{{{}:{}:{}:{}}}:{}",
            self.prefix.len(),
            self.prefix,
            entity.len(),
            entity,
            suffix
        )
    }

    /// Formats a key using an explicit hash-tag mode.
    pub fn key(&self, mode: HashTagMode, scope: &str, id: &str) -> String {
        match mode {
            HashTagMode::NamespaceScoped => self.namespace_scoped(scope, id),
            HashTagMode::EntityScoped => self.entity_scoped(scope, id),
        }
    }
}

/// Escapes `%` and `:` so a segment can sit before the final key segment.
fn escape_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for ch in segment.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ':' => out.push_str("%3A"),
            other => out.push(other),
        }
    }
    out
}

/// Escapes characters that would terminate or confuse a Cluster hash tag.
fn escape_tag_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for ch in segment.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '{' => out.push_str("%7B"),
            '}' => out.push_str("%7D"),
            other => out.push(other),
        }
    }
    out
}

/// A validated, non-zero lease TTL in milliseconds, safe for Lua arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LeaseTtl {
    ms: u64,
}

impl LeaseTtl {
    /// Creates a lease TTL from milliseconds, rejecting zero.
    pub fn from_millis(ms: u64) -> Result<Self, RedisError> {
        if ms == 0 {
            return Err(RedisError::LeaseTtl(
                "lease TTL must be greater than zero".into(),
            ));
        }
        Ok(Self {
            ms: ms.min(MAX_LEASE_TTL_MS),
        })
    }

    /// Returns the TTL in milliseconds (always in `1..=MAX_LEASE_TTL_MS`).
    pub fn as_millis(self) -> u64 {
        self.ms
    }

    /// Returns the TTL as an `i64` suitable for Redis `PX`/`PEXPIRE` arguments.
    pub fn as_i64(self) -> i64 {
        self.ms as i64
    }

    /// Computes `now_ms + ttl_ms`, clamped strictly below the Lua-safe limit.
    pub fn deadline_from(self, now_ms: u64) -> u64 {
        now_ms.saturating_add(self.ms).min(MAX_SAFE_LUA_INT - 1)
    }
}

impl TryFrom<Duration> for LeaseTtl {
    type Error = RedisError;

    fn try_from(duration: Duration) -> Result<Self, Self::Error> {
        if duration.is_zero() {
            return Err(RedisError::LeaseTtl(
                "lease TTL must be greater than zero".into(),
            ));
        }
        let ms = duration.as_millis().clamp(1, MAX_LEASE_TTL_MS as u128) as u64;
        Ok(Self { ms })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn extract_hash_tag(key: &str) -> Option<&str> {
        let start = key.find('{')? + 1;
        let end = start + key[start..].find('}')?;
        (end > start).then_some(&key[start..end])
    }

    #[test]
    fn namespace_rejects_empty_and_braces() {
        assert!(RedisNamespace::new("").is_err());
        assert!(RedisNamespace::new(":").is_err());
        assert!(RedisNamespace::new("{rume:cache}:").is_err());
        assert_eq!(
            RedisNamespace::new("rume:cache:").unwrap().prefix(),
            "rume:cache"
        );
    }

    #[test]
    fn from_prefixed_accepts_exactly_a_tag_or_tag_with_colon() {
        assert_eq!(
            RedisNamespace::from_prefixed("{rume:cache}")
                .unwrap()
                .prefix(),
            "rume:cache"
        );
        assert_eq!(
            RedisNamespace::from_prefixed("{rume:cache}:")
                .unwrap()
                .prefix(),
            "rume:cache"
        );
        assert_eq!(
            RedisNamespace::from_prefixed("rume:cache:")
                .unwrap()
                .prefix(),
            "rume:cache"
        );

        // Text outside the tag would be silently dropped, so it is rejected.
        assert!(RedisNamespace::from_prefixed("garbage{rume:cache}").is_err());
        assert!(RedisNamespace::from_prefixed("{rume:cache}:suffix").is_err());
        assert!(RedisNamespace::from_prefixed("pre{rume:cache}:post").is_err());
        assert!(RedisNamespace::from_prefixed("{}").is_err());
        assert!(RedisNamespace::from_prefixed("{rume:cache").is_err());
    }

    #[test]
    fn format_preserving_helpers_keep_historical_keys() {
        let namespace = RedisNamespace::new("rume:presence:").unwrap();
        assert_eq!(
            namespace.plain("acme:presence-teams.7"),
            "rume:presence:acme:presence-teams.7"
        );

        let namespace = RedisNamespace::new("rume:idempotency:").unwrap();
        assert_eq!(namespace.tagged("job-1"), "rume:idempotency:{job-1}");
        assert_eq!(namespace.tagged("a}b"), "rume:idempotency:{a%7Db}");
    }

    proptest! {
        #[test]
        fn invalid_prefixes_always_error(prefix in ".*") {
            let trimmed = prefix.trim_end_matches(':');
            let expected_ok = !trimmed.is_empty()
                && !trimmed.contains('{')
                && !trimmed.contains('}');
            prop_assert_eq!(RedisNamespace::new(prefix).is_ok(), expected_ok);
        }

        #[test]
        fn tagged_keys_are_injective_and_share_hash_tag(k1 in ".*", k2 in ".*") {
            let namespace = RedisNamespace::new("rume:idempotency").unwrap();
            let a = namespace.tagged(&k1);
            let b = namespace.tagged(&k2);
            prop_assert_eq!(a == b, k1 == k2);
            let tag_a = extract_hash_tag(&a);
            if !k1.is_empty() {
                prop_assert!(tag_a.is_some());
            }
            if k1 == k2 {
                prop_assert_eq!(tag_a, extract_hash_tag(&b));
            }
        }

        #[test]
        fn namespace_scoped_keys_are_injective(
            ns in "[a-z:]{1,12}",
            sub1 in ".*",
            sub2 in ".*",
            id1 in ".*",
            id2 in ".*",
        ) {
            let ns = ns.trim_matches(':');
            prop_assume!(!ns.is_empty());
            let namespace = RedisNamespace::new(ns).unwrap();
            let k1 = namespace.namespace_scoped(&sub1, &id1);
            let k2 = namespace.namespace_scoped(&sub2, &id2);
            prop_assert_eq!(k1 == k2, sub1 == sub2 && id1 == id2);
        }

        #[test]
        fn entity_scoped_keys_are_injective(
            ns in "[a-z:]{1,12}",
            entity1 in ".*",
            entity2 in ".*",
            suffix1 in ".*",
            suffix2 in ".*",
        ) {
            let ns = ns.trim_matches(':');
            prop_assume!(!ns.is_empty());
            let namespace = RedisNamespace::new(ns).unwrap();
            let k1 = namespace.entity_scoped(&entity1, &suffix1);
            let k2 = namespace.entity_scoped(&entity2, &suffix2);
            prop_assert_eq!(k1 == k2, entity1 == entity2 && suffix1 == suffix2);
        }

        #[test]
        fn namespace_keys_share_the_hash_tag(ns in "[a-z:]{1,12}", a in ".*", b in ".*") {
            let ns = ns.trim_matches(':');
            prop_assume!(!ns.is_empty());
            let namespace = RedisNamespace::new(ns).unwrap();
            let k1 = namespace.namespace_scoped(&a, &b);
            let k2 = namespace.namespace_scoped(&b, &a);
            prop_assert_eq!(extract_hash_tag(&k1), extract_hash_tag(&k2));
            prop_assert!(extract_hash_tag(&k1).is_some());
        }

        #[test]
        fn entity_keys_share_the_hash_tag(ns in "[a-z:]{1,12}", entity in ".*", a in ".*", b in ".*") {
            let ns = ns.trim_matches(':');
            prop_assume!(!ns.is_empty());
            let namespace = RedisNamespace::new(ns).unwrap();
            let k1 = namespace.entity_scoped(&entity, &a);
            let k2 = namespace.entity_scoped(&entity, &b);
            prop_assert_eq!(extract_hash_tag(&k1), extract_hash_tag(&k2));
            prop_assert!(extract_hash_tag(&k1).is_some());
        }

        #[test]
        fn lease_ttl_rejects_zero_and_stays_lua_safe(duration in any::<Duration>()) {
            match LeaseTtl::try_from(duration) {
                Ok(ttl) => {
                    prop_assert!(ttl.as_millis() >= 1);
                    prop_assert!(ttl.as_millis() <= MAX_LEASE_TTL_MS);
                    prop_assert!(ttl.as_millis() < MAX_SAFE_LUA_INT);
                    prop_assert!(ttl.deadline_from(1_700_000_000_000) < MAX_SAFE_LUA_INT);
                }
                Err(_) => prop_assert!(duration.is_zero()),
            }
        }
    }
}
