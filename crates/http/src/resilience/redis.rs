//! Production Redis-backed sliding-window rate limiter.
//!
//! Provides:
//! - Multi-instance, cluster-wide sliding-window rate limiting
//! - Atomic Redis Lua scripts with ZADD and ZREMRANGEBYSCORE
//! - Millisecond sliding-window evaluation and accurate retry-after calculation

use std::fmt::Debug;
use std::sync::LazyLock;

use rume_data::redis::{RedisNamespace, RedisPool};

use crate::resilience::error::ResilienceError;
use crate::resilience::rate_limiter::{RateLimitConfig, RateLimitStatus};

static SLIDING_WINDOW_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local key = KEYS[1]
        local redis_time = redis.call('TIME')
        local now = tonumber(redis_time[1]) * 1000 + math.floor(tonumber(redis_time[2]) / 1000)
        local window = tonumber(ARGV[1])
        local max_requests = tonumber(ARGV[2])
        local member = ARGV[3]
        local clear_before = now - window

        redis.call('ZREMRANGEBYSCORE', key, '-inf', clear_before)
        local current_requests = redis.call('ZCARD', key)

        if current_requests < max_requests then
            redis.call('ZADD', key, now, member)
            redis.call('PEXPIRE', key, window)
            return {1, max_requests - current_requests - 1, math.ceil(window / 1000)}
        else
            local oldest = redis.call('ZRANGE', key, 0, 0, 'WITHSCORES')
            local retry_after = 1
            if oldest and #oldest >= 2 then
                local oldest_score = tonumber(oldest[2])
                retry_after = math.max(1, math.ceil((oldest_score + window - now) / 1000))
            end
            return {0, 0, retry_after}
        end
        "#,
    )
});

/// Cluster-wide sliding-window rate limiter powered by Redis.
#[derive(Clone)]
pub struct RedisRateLimiter {
    pool: RedisPool,
    config: RateLimitConfig,
    namespace: RedisNamespace,
}

impl Debug for RedisRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisRateLimiter")
            .field("config", &self.config)
            .field("namespace", &self.namespace)
            .finish()
    }
}

impl RedisRateLimiter {
    /// Creates a new Redis rate limiter.
    pub fn new(pool: RedisPool, config: RateLimitConfig) -> Self {
        Self {
            pool,
            config,
            namespace: RedisNamespace::new("rume:ratelimit")
                .expect("the built-in rate limit namespace is valid"),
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
    pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, ResilienceError> {
        self.namespace = RedisNamespace::from_prefixed(prefix)
            .map_err(|e| ResilienceError::Backend(e.to_string()))?;
        Ok(self)
    }

    /// Returns a reference to the configuration.
    pub fn config(&self) -> &RateLimitConfig {
        &self.config
    }

    /// Evaluates if a request from `key` is within limits across the cluster.
    pub async fn check(&self, key: &str) -> Result<RateLimitStatus, ResilienceError> {
        let redis_key = self.namespace.member(key);
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| ResilienceError::Backend(e.to_string()))?;

        let window_ms = Self::effective_window_ms(self.config.window);
        let max_req = self.config.max_requests as i64;
        let rand_id = rume_foundation::id::uuid_v4().to_string();

        // Why: `redis.replicate_commands()` is required on Redis < 7.0 before calling
        // non-deterministic `TIME` followed by write commands (`ZREMRANGEBYSCORE`, `ZADD`,
        // `PEXPIRE`), and `window_ms` is clamped to `>= 1` so sub-millisecond windows never
        // issue `PEXPIRE key 0` (`RC-04`).
        let res: (i64, i64, i64) = SLIDING_WINDOW_SCRIPT
            .key(&redis_key)
            .arg(window_ms)
            .arg(max_req)
            .arg(&rand_id)
            .invoke_async(&mut *conn)
            .await
            .map_err(|e| ResilienceError::Backend(e.to_string()))?;

        if res.0 == 1 {
            Ok(RateLimitStatus {
                limit: self.config.max_requests,
                remaining: res.1 as u32,
                reset_after_secs: res.2 as u64,
            })
        } else {
            Err(ResilienceError::RateLimited {
                retry_after_secs: res.2 as u64,
            })
        }
    }

    fn effective_window_ms(window: std::time::Duration) -> i64 {
        i64::try_from(window.as_millis().max(1)).unwrap_or(i64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::RedisRateLimiter;

    #[test]
    fn sub_millisecond_window_clamps_to_at_least_one_ms() {
        assert_eq!(
            RedisRateLimiter::effective_window_ms(Duration::from_micros(500)),
            1
        );
        assert_eq!(RedisRateLimiter::effective_window_ms(Duration::ZERO), 1);
        assert_eq!(
            RedisRateLimiter::effective_window_ms(Duration::from_millis(250)),
            250
        );
    }
}
