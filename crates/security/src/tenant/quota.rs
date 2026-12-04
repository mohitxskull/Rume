//! Distributed tenant cache quota tracking.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use rume_data::cache::error::CacheError;
use rume_foundation::time::{MonotonicInstant, monotonic_now};

/// Pinned boxed future for quota operations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opaque token identifying a single acquired quota lease.
///
/// Passing this token to [`TenantQuotaStore::release_lease`] ensures a late
/// completion only releases its own lease and never evicts a replacement lease.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LeaseId(String);

impl LeaseId {
    /// Creates a new unique lease identifier.
    pub fn new() -> Self {
        Self(format!("lease-{}", rume_foundation::id::uuid_v4()))
    }

    /// Returns the underlying string representation of the lease identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for LeaseId {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_ttl(ttl: Option<Duration>) -> Result<(), CacheError> {
    if let Some(d) = ttl
        && d.is_zero()
    {
        return Err(CacheError::Backend(
            "quota window/TTL must be greater than zero".into(),
        ));
    }
    Ok(())
}

/// Outcome of reserving a quota slot for a key prior to a cache write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyReservation {
    /// A brand-new slot was inserted for this key; caller owns rollback on write failure.
    NewlyReserved,
    /// The key was already actively tracked; its existing expiration was left untouched
    /// so a failed overwrite cannot shorten or remove it.
    AlreadyTracked,
    /// The tenant has reached `max_keys` and this key is not currently tracked.
    QuotaExceeded,
}

/// Trait for tracking and enforcing tenant cache quotas across single or multiple instances.
pub trait TenantQuotaStore: Send + Sync + 'static {
    /// Attempts to record a new key for `tenant_id`.
    ///
    /// Returns `Ok(true)` if acquired, or `Ok(false)` if `max_keys` would be exceeded.
    fn acquire<'a>(
        &'a self,
        tenant_id: &'a str,
        max_keys: usize,
        window: Duration,
    ) -> BoxFuture<'a, Result<bool, CacheError>>;

    /// Decrements the active key count for `tenant_id`.
    fn release<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<(), CacheError>>;

    /// Attempts to acquire a tracked lease for `tenant_id` valid for `window`.
    ///
    /// Returns `Ok(Some(lease_id))` if acquired, or `Ok(None)` if `max_keys` would be exceeded.
    fn acquire_lease<'a>(
        &'a self,
        tenant_id: &'a str,
        max_keys: usize,
        window: Duration,
    ) -> BoxFuture<'a, Result<Option<LeaseId>, CacheError>> {
        let lease_id = LeaseId::new();
        Box::pin(async move {
            if self
                .record_key(tenant_id, lease_id.as_str(), Some(window), max_keys)
                .await?
            {
                Ok(Some(lease_id))
            } else {
                Ok(None)
            }
        })
    }

    /// Releases a specific `lease_id` previously returned by [`TenantQuotaStore::acquire_lease`].
    ///
    /// If the lease already expired or was evicted, this is a no-op and never affects
    /// other active leases for `tenant_id`.
    fn release_lease<'a>(
        &'a self,
        tenant_id: &'a str,
        lease_id: &'a LeaseId,
    ) -> BoxFuture<'a, Result<(), CacheError>> {
        self.remove_key(tenant_id, lease_id.as_str())
    }

    /// Records a new key with optional TTL for `tenant_id`.
    ///
    /// # Contract Invariants (CRITICAL — MANDATORY METHOD):
    /// This method is intentionally **NOT defaulted** to delegate to `self.acquire()`.
    /// In multi-tenant cache management, writes to an *already existing* key (updates or TTL refreshes)
    /// must be idempotent and NEVER consume additional quota slots. If an implementation delegates
    /// `record_key` to a blind counter increment (`acquire`), cache overwrite loops will rapidly
    /// exhaust tenant quotas and cause spurious `QuotaExceeded` rejections.
    ///
    /// Implementations MUST:
    /// 1. Exclude or prune expired keys before evaluating `max_keys`.
    /// 2. Deduplicate by `key`: if `key` already exists for `tenant_id`, update its TTL without incrementing count.
    /// 3. Return `Ok(false)` only when `key` is new and active unexpired keys >= `max_keys`.
    fn record_key<'a>(
        &'a self,
        tenant_id: &'a str,
        key: &'a str,
        ttl: Option<std::time::Duration>,
        max_keys: usize,
    ) -> BoxFuture<'a, Result<bool, CacheError>>;

    /// Reserves a quota slot for `key` prior to writing to the backing cache without
    /// modifying the expiration of an already-tracked key.
    ///
    /// Returns [`KeyReservation::AlreadyTracked`] when `key` is already present and
    /// unexpired (preserving its current expiration until the caller confirms the write
    /// succeeded and refreshes via [`TenantQuotaStore::record_key`]),
    /// [`KeyReservation::NewlyReserved`] when a new slot was inserted for this call, or
    /// [`KeyReservation::QuotaExceeded`] when `max_keys` would be exceeded.
    ///
    /// # Contract Invariants (MANDATORY METHOD):
    /// Intentionally **NOT defaulted** to delegate to [`TenantQuotaStore::record_key`]: that
    /// method refreshes an existing key's TTL and cannot tell the caller the key already
    /// existed, so a default would report `NewlyReserved` for a tracked key. A failed overwrite
    /// would then shorten the existing reservation and, if the existence check also failed,
    /// grant the caller rollback ownership of a slot it never created. Every store must
    /// implement the non-mutating existing-key path itself.
    fn reserve_key<'a>(
        &'a self,
        tenant_id: &'a str,
        key: &'a str,
        ttl: Option<std::time::Duration>,
        max_keys: usize,
    ) -> BoxFuture<'a, Result<KeyReservation, CacheError>>;

    /// Removes a key from quota tracking for `tenant_id`.
    ///
    /// Implementations MUST remove the specific `key` and only decrement quota if that key was
    /// actively present and tracked.
    fn remove_key<'a>(
        &'a self,
        tenant_id: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), CacheError>>;

    /// Returns the active cached key count for `tenant_id`.
    fn count<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<usize, CacheError>>;

    /// Resets the cached key count for `tenant_id` to zero (e.g. after full tenant eviction).
    fn reset<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<(), CacheError>>;
}

type TenantKeyStore = std::collections::HashMap<String, Option<MonotonicInstant>>;
type TenantKeyRegistry =
    std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, TenantKeyStore>>>;

/// Thread-safe in-memory tenant quota store suitable for testing and single-instance deployments.
#[derive(Debug, Clone, Default)]
pub struct InMemoryTenantQuotaStore {
    keys: TenantKeyRegistry,
}

impl InMemoryTenantQuotaStore {
    /// Creates a new in-memory tenant quota store.
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_expired_inline(tenant_keys: &mut TenantKeyStore, now: MonotonicInstant) {
        tenant_keys.retain(|_, expires_at| match expires_at {
            Some(exp) => *exp > now,
            None => true,
        });
    }
}

impl TenantQuotaStore for InMemoryTenantQuotaStore {
    fn acquire<'a>(
        &'a self,
        tenant_id: &'a str,
        max_keys: usize,
        window: Duration,
    ) -> BoxFuture<'a, Result<bool, CacheError>> {
        let unique_id = format!("lease-{}", rume_foundation::id::uuid_v4());
        Box::pin(async move {
            self.record_key(tenant_id, &unique_id, Some(window), max_keys)
                .await
        })
    }

    fn release<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<(), CacheError>> {
        let tid = tenant_id.to_string();
        Box::pin(async move {
            let mut map = self.keys.write().await;
            let now = monotonic_now();
            if let Some(tenant_map) = map.get_mut(&tid) {
                Self::prune_expired_inline(tenant_map, now);
                if let Some(first_key) = tenant_map.keys().next().cloned() {
                    tenant_map.remove(&first_key);
                }
                if tenant_map.is_empty() {
                    map.remove(&tid);
                }
            }
            Ok(())
        })
    }

    fn record_key<'a>(
        &'a self,
        tenant_id: &'a str,
        key: &'a str,
        ttl: Option<std::time::Duration>,
        max_keys: usize,
    ) -> BoxFuture<'a, Result<bool, CacheError>> {
        let tid = tenant_id.to_string();
        let k = key.to_string();
        Box::pin(async move {
            validate_ttl(ttl)?;
            let mut map = self.keys.write().await;
            let now = monotonic_now();
            let expires_at = ttl.map(|d| now + d);
            if let Some(tenant_map) = map.get_mut(&tid) {
                Self::prune_expired_inline(tenant_map, now);
                if let Some(slot) = tenant_map.get_mut(&k) {
                    // Key already exists for this tenant: repeated writes/updates refresh TTL without consuming quota
                    *slot = expires_at;
                    return Ok(true);
                }
                if tenant_map.len() >= max_keys {
                    if tenant_map.is_empty() {
                        map.remove(&tid);
                    }
                    return Ok(false);
                }
                tenant_map.insert(k, expires_at);
                return Ok(true);
            }
            if max_keys == 0 {
                return Ok(false);
            }
            let mut tenant_map = TenantKeyStore::new();
            tenant_map.insert(k, expires_at);
            map.insert(tid, tenant_map);
            Ok(true)
        })
    }

    fn reserve_key<'a>(
        &'a self,
        tenant_id: &'a str,
        key: &'a str,
        ttl: Option<std::time::Duration>,
        max_keys: usize,
    ) -> BoxFuture<'a, Result<KeyReservation, CacheError>> {
        let tid = tenant_id.to_string();
        let k = key.to_string();
        Box::pin(async move {
            validate_ttl(ttl)?;
            let mut map = self.keys.write().await;
            let now = monotonic_now();
            let expires_at = ttl.map(|d| now + d);
            if let Some(tenant_map) = map.get_mut(&tid) {
                Self::prune_expired_inline(tenant_map, now);
                if tenant_map.contains_key(&k) {
                    // Preserve existing expiration untouched until the overwrite succeeds.
                    return Ok(KeyReservation::AlreadyTracked);
                }
                if tenant_map.len() >= max_keys {
                    if tenant_map.is_empty() {
                        map.remove(&tid);
                    }
                    return Ok(KeyReservation::QuotaExceeded);
                }
                tenant_map.insert(k, expires_at);
                return Ok(KeyReservation::NewlyReserved);
            }
            if max_keys == 0 {
                return Ok(KeyReservation::QuotaExceeded);
            }
            let mut tenant_map = TenantKeyStore::new();
            tenant_map.insert(k, expires_at);
            map.insert(tid, tenant_map);
            Ok(KeyReservation::NewlyReserved)
        })
    }

    fn remove_key<'a>(
        &'a self,
        tenant_id: &'a str,
        key: &'a str,
    ) -> BoxFuture<'a, Result<(), CacheError>> {
        let tid = tenant_id.to_string();
        let k = key.to_string();
        Box::pin(async move {
            let mut map = self.keys.write().await;
            let now = monotonic_now();
            if let Some(tenant_map) = map.get_mut(&tid) {
                Self::prune_expired_inline(tenant_map, now);
                tenant_map.remove(&k);
                if tenant_map.is_empty() {
                    map.remove(&tid);
                }
            }
            Ok(())
        })
    }

    fn count<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<usize, CacheError>> {
        let tid = tenant_id.to_string();
        Box::pin(async move {
            let now = monotonic_now();
            let (active, needs_prune) = {
                let map = self.keys.read().await;
                if let Some(tenant_map) = map.get(&tid) {
                    let active = tenant_map
                        .values()
                        .filter(|exp| exp.is_none_or(|t| t > now))
                        .count();
                    let needs_prune = tenant_map.is_empty() || active < tenant_map.len();
                    (active, needs_prune)
                } else {
                    (0, false)
                }
            };
            if needs_prune {
                let mut map = self.keys.write().await;
                if let Some(tenant_map) = map.get_mut(&tid) {
                    Self::prune_expired_inline(tenant_map, now);
                    if tenant_map.is_empty() {
                        map.remove(&tid);
                    }
                }
            }
            Ok(active)
        })
    }

    fn reset<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<(), CacheError>> {
        let tid = tenant_id.to_string();
        Box::pin(async move {
            let mut keys = self.keys.write().await;
            keys.remove(&tid);
            Ok(())
        })
    }
}

#[cfg(feature = "redis")]
pub use redis_store::RedisTenantQuotaStore;

#[cfg(feature = "redis")]
mod redis_store {
    use super::*;
    use rume_data::redis::{RedisNamespace, RedisPool};
    use std::fmt::Debug;
    use std::sync::LazyLock;

    /// Production Redis-backed [`TenantQuotaStore`] coordinating tenant cache quotas across a cluster.
    #[derive(Clone)]
    pub struct RedisTenantQuotaStore {
        pool: RedisPool,
        namespace: RedisNamespace,
    }

    // Why: A tenant's sorted set holds entries with heterogeneous (or unbounded) expirations.
    // Blindly calling `PEXPIRE KEYS[1] ttl_ms` on every `ZADD` would cause a short-lived key to
    // wipe out the whole sorted set before longer-lived keys expire (or expire `+inf` entries).
    // Instead, inspect the highest-scoring member via `ZREVRANGE ... WITHSCORES` and `PERSIST`
    // when any member is unbounded (`ttl_ms < 0` or `+inf`/`inf`), or `PEXPIRE` up to the
    // furthest member's remaining milliseconds.
    pub(super) const REDIS_RECORD_KEY_SCRIPT: &str = r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local t = redis.call('TIME')
        local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
        local count = redis.call('ZCARD', KEYS[1])
        local exists = redis.call('ZSCORE', KEYS[1], ARGV[3])
        if not exists and count >= tonumber(ARGV[2]) then
            return 0
        else
            local ttl_ms = tonumber(ARGV[1])
            local score
            if ttl_ms < 0 then
                score = '+inf'
            else
                score = now_ms + ttl_ms
            end
            redis.call('ZADD', KEYS[1], score, ARGV[3])
            local top = redis.call('ZREVRANGE', KEYS[1], 0, 0, 'WITHSCORES')
            local max_score_str = top[2]
            local max_score = max_score_str and tonumber(max_score_str) or nil
            if ttl_ms < 0 or max_score_str == 'inf' or max_score_str == '+inf' or not max_score or max_score == math.huge then
                redis.call('PERSIST', KEYS[1])
            else
                redis.call('PEXPIRE', KEYS[1], math.max(1, math.ceil(max_score - now_ms)))
            end
            return 1
        end
    "#;

    pub(super) const REDIS_RESERVE_KEY_SCRIPT: &str = r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local t = redis.call('TIME')
        local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
        local exists = redis.call('ZSCORE', KEYS[1], ARGV[3])
        if exists then
            return 2
        end
        local count = redis.call('ZCARD', KEYS[1])
        if count >= tonumber(ARGV[2]) then
            return 0
        end
        local ttl_ms = tonumber(ARGV[1])
        local score
        if ttl_ms < 0 then
            score = '+inf'
        else
            score = now_ms + ttl_ms
        end
        redis.call('ZADD', KEYS[1], score, ARGV[3])
        local top = redis.call('ZREVRANGE', KEYS[1], 0, 0, 'WITHSCORES')
        local max_score_str = top[2]
        local max_score = max_score_str and tonumber(max_score_str) or nil
        if ttl_ms < 0 or max_score_str == 'inf' or max_score_str == '+inf' or not max_score or max_score == math.huge then
            redis.call('PERSIST', KEYS[1])
        else
            redis.call('PEXPIRE', KEYS[1], math.max(1, math.ceil(max_score - now_ms)))
        end
        return 1
    "#;

    pub(super) const REDIS_COUNT_SCRIPT: &str = r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local t = redis.call('TIME')
        local now_ms = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
        return redis.call('ZCARD', KEYS[1])
    "#;

    const REDIS_RELEASE_SCRIPT: &str = r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local server_time = redis.call('TIME')
        local now_ms = tonumber(server_time[1]) * 1000 + math.floor(tonumber(server_time[2]) / 1000)
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
        local oldest = redis.call('ZRANGE', KEYS[1], 0, 0)
        if oldest and #oldest > 0 then
            redis.call('ZREM', KEYS[1], oldest[1])
        end
        return 1
    "#;

    static RECORD_KEY: LazyLock<redis::Script> =
        LazyLock::new(|| redis::Script::new(REDIS_RECORD_KEY_SCRIPT));
    static RESERVE_KEY: LazyLock<redis::Script> =
        LazyLock::new(|| redis::Script::new(REDIS_RESERVE_KEY_SCRIPT));
    static COUNT_KEYS: LazyLock<redis::Script> =
        LazyLock::new(|| redis::Script::new(REDIS_COUNT_SCRIPT));
    static RELEASE_KEY: LazyLock<redis::Script> =
        LazyLock::new(|| redis::Script::new(REDIS_RELEASE_SCRIPT));

    impl Debug for RedisTenantQuotaStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RedisTenantQuotaStore")
                .field("namespace", &self.namespace)
                .finish()
        }
    }

    impl RedisTenantQuotaStore {
        /// Creates a new Redis tenant quota store.
        pub fn new(pool: RedisPool) -> Self {
            Self {
                pool,
                namespace: RedisNamespace::new("rume:quota")
                    .expect("the built-in quota namespace is valid"),
            }
        }

        /// Configures a custom key namespace.
        pub fn with_namespace(mut self, namespace: RedisNamespace) -> Self {
            self.namespace = namespace;
            self
        }

        /// Configures a custom key prefix.
        ///
        /// Invalid prefixes return an error instead of silently keeping the default.
        pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, CacheError> {
            self.namespace = RedisNamespace::from_prefixed(prefix)
                .map_err(|e| CacheError::Backend(e.to_string()))?;
            Ok(self)
        }

        // Why: the entity-scoped format keeps every key for a tenant on one Redis
        // Cluster hash slot while length-prefixing the namespace and tenant so
        // distinct tenants can never collide.
        pub(super) fn key(&self, tenant_id: &str) -> String {
            self.namespace.entity_scoped(tenant_id, "keys")
        }
    }

    impl TenantQuotaStore for RedisTenantQuotaStore {
        fn acquire<'a>(
            &'a self,
            tenant_id: &'a str,
            max_keys: usize,
            window: Duration,
        ) -> BoxFuture<'a, Result<bool, CacheError>> {
            // Use UUID instead of SystemTime nanos to avoid lease-id collisions when concurrent
            // requests share the same nanosecond across multi-instance nodes.
            let unique_id = format!("lease-{}", rume_foundation::id::uuid_v4());
            Box::pin(async move {
                self.record_key(tenant_id, &unique_id, Some(window), max_keys)
                    .await
            })
        }

        fn record_key<'a>(
            &'a self,
            tenant_id: &'a str,
            key: &'a str,
            ttl: Option<std::time::Duration>,
            max_keys: usize,
        ) -> BoxFuture<'a, Result<bool, CacheError>> {
            let k = self.key(tenant_id);
            let k_item = key.to_string();

            Box::pin(async move {
                validate_ttl(ttl)?;
                // Round positive sub-millisecond durations up to 1ms so Redis
                // millisecond TTLs never truncate a positive window to 0ms.
                let ttl_ms: i64 = match ttl {
                    Some(t) => i64::try_from(t.as_millis().max(1)).unwrap_or(i64::MAX),
                    None => -1,
                };

                let mut conn = self
                    .pool
                    .get()
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                let res: i32 = RECORD_KEY
                    .key(&k)
                    .arg(ttl_ms)
                    .arg(max_keys)
                    .arg(&k_item)
                    .invoke_async(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                Ok(res == 1)
            })
        }

        fn reserve_key<'a>(
            &'a self,
            tenant_id: &'a str,
            key: &'a str,
            ttl: Option<std::time::Duration>,
            max_keys: usize,
        ) -> BoxFuture<'a, Result<super::KeyReservation, CacheError>> {
            let k = self.key(tenant_id);
            let k_item = key.to_string();

            Box::pin(async move {
                validate_ttl(ttl)?;
                let ttl_ms: i64 = match ttl {
                    Some(t) => i64::try_from(t.as_millis().max(1)).unwrap_or(i64::MAX),
                    None => -1,
                };

                let mut conn = self
                    .pool
                    .get()
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                let res: i32 = RESERVE_KEY
                    .key(&k)
                    .arg(ttl_ms)
                    .arg(max_keys)
                    .arg(&k_item)
                    .invoke_async(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                Ok(match res {
                    2 => super::KeyReservation::AlreadyTracked,
                    1 => super::KeyReservation::NewlyReserved,
                    _ => super::KeyReservation::QuotaExceeded,
                })
            })
        }

        fn remove_key<'a>(
            &'a self,
            tenant_id: &'a str,
            key: &'a str,
        ) -> BoxFuture<'a, Result<(), CacheError>> {
            let k = self.key(tenant_id);
            let k_item = key.to_string();
            Box::pin(async move {
                let mut conn = self
                    .pool
                    .get()
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                redis::cmd("ZREM")
                    .arg(&k)
                    .arg(&k_item)
                    .query_async::<()>(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                Ok(())
            })
        }

        fn release<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<(), CacheError>> {
            let k = self.key(tenant_id);
            Box::pin(async move {
                let mut conn = self
                    .pool
                    .get()
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                // Why: prune expired members using Redis server TIME before popping
                // rank 0 so `release` frees an active slot rather than an already-expired
                // entry. `replicate_commands()` is required on Redis 5/6 after `TIME`.
                RELEASE_KEY
                    .key(&k)
                    .invoke_async::<()>(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                Ok(())
            })
        }

        fn count<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<usize, CacheError>> {
            let k = self.key(tenant_id);
            Box::pin(async move {
                let mut conn = self
                    .pool
                    .get()
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                let count: usize = COUNT_KEYS
                    .key(&k)
                    .invoke_async(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                Ok(count)
            })
        }

        fn reset<'a>(&'a self, tenant_id: &'a str) -> BoxFuture<'a, Result<(), CacheError>> {
            let k = self.key(tenant_id);
            Box::pin(async move {
                let mut conn = self
                    .pool
                    .get()
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                redis::cmd("DEL")
                    .arg(&k)
                    .query_async::<()>(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;

                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_acquire_lease_and_release_lease_never_evicts_replacement_lease() {
        let clock = std::sync::Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        rume_foundation::time::scope(clock.clone(), async move {
            let store = InMemoryTenantQuotaStore::new();
            let tenant = "tenant-lease-isolation";

            // 1. Request A acquires lease_a with a short 20ms TTL at max_keys=1
            let lease_a = store
                .acquire_lease(tenant, 1, Duration::from_millis(20))
                .await
                .unwrap()
                .expect("lease_a should be acquired");

            // 2. Lease A expires while request A is still running
            clock.advance(Duration::from_millis(30));

            // 3. Request B acquires replacement lease_b with 60s TTL
            let lease_b = store
                .acquire_lease(tenant, 1, Duration::from_secs(60))
                .await
                .unwrap()
                .expect("lease_b should be acquired after lease_a expired");

            // 4. Late completion of request A releases lease_a -> must be a no-op
            store.release_lease(tenant, &lease_a).await.unwrap();
            assert_eq!(
                store.count(tenant).await.unwrap(),
                1,
                "releasing expired lease_a must not evict active lease_b"
            );

            // 5. Third request is still blocked while lease_b is active
            assert!(
                store
                    .acquire_lease(tenant, 1, Duration::from_secs(60))
                    .await
                    .unwrap()
                    .is_none()
            );

            // 6. Releasing lease_b frees the slot
            store.release_lease(tenant, &lease_b).await.unwrap();
            assert_eq!(store.count(tenant).await.unwrap(), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn test_in_memory_quota_rejects_zero_window_and_allows_sub_ms() {
        let store = InMemoryTenantQuotaStore::new();
        let err = store
            .acquire("t1", 1, Duration::ZERO)
            .await
            .expect_err("Duration::ZERO must be rejected");
        assert!(err.to_string().contains("greater than zero"));

        let err = store
            .acquire_lease("t1", 1, Duration::ZERO)
            .await
            .expect_err("Duration::ZERO must be rejected");
        assert!(err.to_string().contains("greater than zero"));

        let err = store
            .record_key("t1", "k1", Some(Duration::ZERO), 1)
            .await
            .expect_err("Duration::ZERO must be rejected");
        assert!(err.to_string().contains("greater than zero"));

        assert!(
            store
                .acquire("t1", 1, Duration::from_micros(500))
                .await
                .unwrap()
        );
    }

    #[cfg(feature = "redis")]
    #[tokio::test]
    async fn test_redis_quota_rejects_zero_window_and_uses_redis_time() {
        let pool =
            rume_data::redis::RedisPool::from_url("redis://127.0.0.1:6379").expect("pool config");
        let store = RedisTenantQuotaStore::new(pool);

        let err = store
            .record_key("t1", "k1", Some(Duration::ZERO), 1)
            .await
            .expect_err("RedisTenantQuotaStore must reject Duration::ZERO");
        assert!(err.to_string().contains("greater than zero"));

        assert!(redis_store::REDIS_RECORD_KEY_SCRIPT.contains("redis.call('TIME')"));
        assert!(redis_store::REDIS_COUNT_SCRIPT.contains("redis.call('TIME')"));
    }

    #[cfg(feature = "redis")]
    #[test]
    fn redis_quota_key_avoids_double_prefix_and_script_sets_rolling_pexpire() {
        let pool =
            rume_data::redis::RedisPool::from_url("redis://127.0.0.1:6379").expect("pool config");
        let store = RedisTenantQuotaStore::new(pool.clone());
        assert_eq!(store.key("t1"), "{10:rume:quota:2:t1}:keys");

        let custom = RedisTenantQuotaStore::new(pool)
            .try_with_prefix("custom:quota:")
            .expect("valid prefix");
        assert_eq!(custom.key("t1"), "{12:custom:quota:2:t1}:keys");

        let script = redis_store::REDIS_RECORD_KEY_SCRIPT;
        assert!(
            script.contains("ZREVRANGE") && script.contains("WITHSCORES"),
            "REDIS_RECORD_KEY_SCRIPT must inspect max score via ZREVRANGE ... WITHSCORES"
        );
        assert!(
            script.contains("PEXPIRE") && script.contains("PERSIST"),
            "REDIS_RECORD_KEY_SCRIPT must maintain rolling PEXPIRE / PERSIST on KEYS[1]"
        );
    }
}
