use std::fmt::Debug;
use std::sync::LazyLock;
use std::time::Duration;

use crate::jobs::error::JobError;
use crate::jobs::job::BoxFuture;
use crate::jobs::reliability::HeartbeatRegistry;
use rume_data::cache::redis::RedisCacheBackend;
use rume_data::redis::{LeaseTtl, RedisNamespace, RedisPool};

static RECORD_HEARTBEAT_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local server_time = redis.call('TIME')
        local now_ms = tonumber(server_time[1]) * 1000 + math.floor(tonumber(server_time[2]) / 1000)
        local expires_at = now_ms + tonumber(ARGV[2])
        redis.call('ZADD', KEYS[1], expires_at, ARGV[1])
        return 1
        "#,
    )
});

static IS_ALIVE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local score = redis.call('ZSCORE', KEYS[1], ARGV[1])
        if not score then return 0 end
        local server_time = redis.call('TIME')
        local now_ms = tonumber(server_time[1]) * 1000 + math.floor(tonumber(server_time[2]) / 1000)
        if tonumber(score) > now_ms then return 1 else return 0 end
        "#,
    )
});

static REAP_DEAD_WORKERS_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local server_time = redis.call('TIME')
        local now_ms = tonumber(server_time[1]) * 1000 + math.floor(tonumber(server_time[2]) / 1000)
        local dead = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', now_ms)
        if #dead > 0 then
            redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_ms)
        end
        return dead
        "#,
    )
});

/// Redis-backed implementation of [`HeartbeatRegistry`].
///
/// Uses Redis Sorted Sets (`ZADD`, `ZSCORE`, `ZRANGEBYSCORE`) to track active worker nodes
/// across a cluster and reliably detect/reap deceased workers.
#[derive(Clone)]
pub struct RedisHeartbeatRegistry {
    pool: RedisPool,
    namespace: RedisNamespace,
}

impl Debug for RedisHeartbeatRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisHeartbeatRegistry")
            .field("namespace", &self.namespace)
            .finish()
    }
}

impl RedisHeartbeatRegistry {
    /// Creates a new heartbeat registry from a [`RedisPool`].
    pub fn new(pool: RedisPool) -> Self {
        Self {
            pool,
            namespace: RedisNamespace::new("rume:jobs")
                .expect("the built-in heartbeat namespace is valid"),
        }
    }

    /// Creates a heartbeat registry from a [`RedisCacheBackend`].
    pub fn from_backend(backend: &RedisCacheBackend) -> Self {
        Self {
            pool: backend.pool().clone(),
            namespace: RedisNamespace::new("rume:jobs")
                .expect("the built-in heartbeat namespace is valid"),
        }
    }

    /// Configures a custom key namespace for heartbeat tracking.
    pub fn with_namespace(mut self, namespace: RedisNamespace) -> Self {
        self.namespace = namespace;
        self
    }

    /// Configures a custom key prefix for heartbeat tracking.
    ///
    /// Invalid prefixes return an error instead of silently keeping the default.
    pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, JobError> {
        self.namespace =
            RedisNamespace::from_prefixed(prefix).map_err(|e| JobError::Fatal(e.to_string()))?;
        Ok(self)
    }

    /// The sorted-set key holding worker heartbeats.
    fn set_key(&self) -> String {
        self.namespace.plain("heartbeats")
    }
}

/// Converts a heartbeat `Duration` into a positive millisecond count safe for Redis scores,
/// rejecting `Duration::ZERO` and clamping huge durations to a Lua-safe lease bound (`P2-14`).
fn heartbeat_ttl_ms(ttl: Duration) -> Result<i64, JobError> {
    LeaseTtl::try_from(ttl)
        .map(LeaseTtl::as_i64)
        .map_err(|_| JobError::Fatal("heartbeat TTL must be greater than zero".into()))
}

impl HeartbeatRegistry for RedisHeartbeatRegistry {
    fn record_heartbeat(
        &self,
        worker_id: &str,
        ttl: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let wid = worker_id.to_string();
        let ttl_ms = heartbeat_ttl_ms(ttl);
        Box::pin(async move {
            let ttl_ms = ttl_ms?;
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| JobError::Fatal(e.to_string()))?;

            // Compute expires_at using Redis server TIME to eliminate host clock skew
            let set_key = self.set_key();
            let _: () = RECORD_HEARTBEAT_SCRIPT
                .key(&set_key)
                .arg(&wid)
                .arg(ttl_ms)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| JobError::Fatal(e.to_string()))?;

            Ok(())
        })
    }

    fn is_alive(&self, worker_id: &str) -> BoxFuture<'_, Result<bool, JobError>> {
        let wid = worker_id.to_string();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| JobError::Fatal(e.to_string()))?;

            // Compare score against Redis server TIME to eliminate host clock skew
            let set_key = self.set_key();
            let alive: i64 = IS_ALIVE_SCRIPT
                .key(&set_key)
                .arg(&wid)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| JobError::Fatal(e.to_string()))?;

            Ok(alive == 1)
        })
    }

    fn reap_dead_workers(&self) -> BoxFuture<'_, Result<Vec<String>, JobError>> {
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| JobError::Fatal(e.to_string()))?;

            // Query dead worker IDs with score <= Redis server TIME, remove them atomically, and return list
            let set_key = self.set_key();
            let dead_workers: Vec<String> = REAP_DEAD_WORKERS_SCRIPT
                .key(&set_key)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| JobError::Fatal(e.to_string()))?;

            Ok(dead_workers)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_ttl_ms_rejects_zero_rounds_sub_ms_up_and_saturates_max() {
        assert!(heartbeat_ttl_ms(Duration::ZERO).is_err());
        assert_eq!(heartbeat_ttl_ms(Duration::from_micros(500)).unwrap(), 1);
        assert_eq!(heartbeat_ttl_ms(Duration::from_secs(30)).unwrap(), 30_000);
        assert_eq!(
            heartbeat_ttl_ms(Duration::MAX).unwrap(),
            rume_data::redis::MAX_LEASE_TTL_MS as i64
        );
    }
}
