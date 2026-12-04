use std::fmt::Debug;
use std::sync::LazyLock;
use std::time::Duration;

use crate::jobs::error::JobError;
use crate::jobs::job::BoxFuture;
use crate::jobs::reliability::HeartbeatRegistry;
use rume_data::cache::redis::RedisCacheBackend;
use rume_data::coordination::lock::conservative_lease_deadline;
use rume_data::redis::RedisPool;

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
    set_key: String,
}

impl Debug for RedisHeartbeatRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisHeartbeatRegistry")
            .field("set_key", &self.set_key)
            .finish()
    }
}

impl RedisHeartbeatRegistry {
    /// Creates a new heartbeat registry from a [`RedisPool`].
    pub fn new(pool: RedisPool) -> Self {
        Self {
            pool,
            set_key: "rume:jobs:heartbeats".to_string(),
        }
    }

    /// Creates a heartbeat registry from a [`RedisCacheBackend`].
    pub fn from_backend(backend: &RedisCacheBackend) -> Self {
        Self {
            pool: backend.pool().clone(),
            set_key: "rume:jobs:heartbeats".to_string(),
        }
    }

    /// Configures a custom key for heartbeat tracking.
    pub fn with_set_key(mut self, key: impl Into<String>) -> Self {
        self.set_key = key.into();
        self
    }
}

/// Converts a heartbeat `Duration` into a positive millisecond count safe for Redis scores,
/// rejecting `Duration::ZERO` and saturating instead of wrapping on huge durations (`P2-14`).
fn heartbeat_ttl_ms(ttl: Duration) -> Result<i64, JobError> {
    if ttl.is_zero() {
        return Err(JobError::Fatal(
            "heartbeat TTL must be greater than zero".into(),
        ));
    }
    Ok(conservative_lease_deadline(ttl).0 as i64)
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
            let _: () = RECORD_HEARTBEAT_SCRIPT
                .key(&self.set_key)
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
            let alive: i64 = IS_ALIVE_SCRIPT
                .key(&self.set_key)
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
            let dead_workers: Vec<String> = REAP_DEAD_WORKERS_SCRIPT
                .key(&self.set_key)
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
