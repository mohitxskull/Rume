//! Redis-backed leader election.

use std::fmt::Debug;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use crate::cache::redis::RedisCacheBackend;
use crate::coordination::error::CoordinationError;
use crate::coordination::leader::{LeaderElector, LeaderLease};
use crate::coordination::lock::{
    CoordinationFuture, checked_lease_deadline, conservative_lease_deadline,
};
use crate::redis::{HashTagMode, RedisNamespace, RedisPool};

static TRY_ACQUIRE_LEADER_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local current = redis.call('GET', KEYS[1])
        if not current then
            local term = redis.call('INCR', KEYS[2])
            local val = tostring(string.len(ARGV[1])) .. ':' .. ARGV[1] .. ':' .. tostring(term)
            redis.call('SET', KEYS[1], val, 'PX', ARGV[2])
            return term
        else
            return nil
        end
        "#,
    )
});

static RENEW_LEADER_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        if redis.replicate_commands then redis.replicate_commands() end
        local current = redis.call('GET', KEYS[1])
        if current then
            local prefix = tostring(string.len(ARGV[1])) .. ':' .. ARGV[1] .. ':'
            if string.sub(current, 1, string.len(prefix)) == prefix then
                local term = string.sub(current, string.len(prefix) + 1)
                if tonumber(term) ~= tonumber(ARGV[3]) then
                    return nil
                end
                local requested_ttl = tonumber(ARGV[2])
                local remaining_ttl = redis.call('PTTL', KEYS[1])
                local effective_ttl = requested_ttl
                if remaining_ttl < 0 or remaining_ttl < requested_ttl then
                    redis.call('PEXPIRE', KEYS[1], requested_ttl)
                else
                    effective_ttl = remaining_ttl
                end
                return {tonumber(term), effective_ttl}
            end
        end
        return nil
        "#,
    )
});

static RESIGN_LEADER_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local current = redis.call('GET', KEYS[1])
        if current then
            local prefix = tostring(string.len(ARGV[1])) .. ':' .. ARGV[1] .. ':'
            if string.sub(current, 1, string.len(prefix)) == prefix then
                local term = string.sub(current, string.len(prefix) + 1)
                if tonumber(term) == tonumber(ARGV[2]) then
                    redis.call('DEL', KEYS[1])
                    return 1
                end
            end
        end
        return 0
        "#,
    )
});

/// Redis-backed implementation of [`LeaderElector`].
///
/// Guarantees:
/// - Distributed leader election across independent processes/nodes.
/// - Monotonically increasing election terms backed by Redis `INCR`.
/// - Automatic leader lease expiration and failover.
#[derive(Clone)]
pub struct RedisLeaderElector {
    pool: RedisPool,
    namespace: RedisNamespace,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Debug for RedisLeaderElector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisLeaderElector")
            .field("namespace", &self.namespace)
            .finish()
    }
}

impl RedisLeaderElector {
    /// Creates a new leader election service from a [`RedisPool`].
    pub fn new(pool: RedisPool) -> Self {
        Self {
            pool,
            namespace: RedisNamespace::new("rume:leader")
                .expect("the built-in leader namespace is valid"),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for local lease deadlines.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Creates a leader elector from a [`RedisCacheBackend`].
    pub fn from_backend(backend: &RedisCacheBackend) -> Self {
        Self {
            pool: backend.pool().clone(),
            namespace: RedisNamespace::new("rume:leader")
                .expect("the built-in leader namespace is valid"),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Configures a custom key namespace for leader election isolation.
    pub fn with_namespace(mut self, namespace: RedisNamespace) -> Self {
        self.namespace = namespace;
        self
    }

    /// Configures a custom key prefix for leader election namespace isolation.
    ///
    /// Invalid prefixes return an error instead of silently keeping the default
    /// namespace.
    pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, CoordinationError> {
        self.namespace = RedisNamespace::from_prefixed(prefix)
            .map_err(|e| CoordinationError::Backend(e.to_string()))?;
        Ok(self)
    }

    fn leader_key(&self, role: &str) -> String {
        self.namespace
            .key(HashTagMode::EntityScoped, role, "leader")
    }

    fn term_key(&self, role: &str) -> String {
        self.namespace.key(HashTagMode::EntityScoped, role, "term")
    }
}

impl LeaderElector for RedisLeaderElector {
    fn try_acquire<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LeaderLease>> {
        let r = role.to_string();
        let c = candidate_id.to_string();
        Box::pin(async move {
            // Why: Compute the conservative deadline before pool checkout and script dispatch
            // so pool wait and network RTT count against the local leader lease (`RC-01`).
            let (ttl_ms, deadline) = conservative_lease_deadline(ttl, &*self.clock);

            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            let leader_key = self.leader_key(&r);
            let term_key = self.term_key(&r);

            // Lua script: if leader key is not set, increment term and set length-prefixed candidate_id:term
            let result: Option<i64> = TRY_ACQUIRE_LEADER_SCRIPT
                .key(&leader_key)
                .key(&term_key)
                .arg(&c)
                .arg(ttl_ms)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if let Some(term) = result {
                Ok(Some(LeaderLease {
                    role: r,
                    candidate_id: c,
                    term: term as u64,
                    expires_at: Some(deadline),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn renew<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        term: u64,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LeaderLease>> {
        let r = role.to_string();
        let c = candidate_id.to_string();
        let term = i64::try_from(term).unwrap_or(i64::MAX);
        Box::pin(async move {
            // Why: Capture `pre_rtt` before pool checkout and script dispatch (`RC-01`) and return
            // both the election term and the effective retained TTL (`max(PTTL, requested_ttl)`)
            // from Lua so `expires_at` reflects the actual retained Redis lease without post-RTT
            // inflation.
            let pre_rtt = self.clock.monotonic_now();
            let (ttl_ms, _) = conservative_lease_deadline(ttl, &*self.clock);

            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            let leader_key = self.leader_key(&r);

            let result: Option<(i64, i64)> = RENEW_LEADER_SCRIPT
                .key(&leader_key)
                .arg(&c)
                .arg(ttl_ms)
                .arg(term)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if let Some((term, effective_ttl_ms)) = result {
                let effective_ms = u64::try_from(effective_ttl_ms.max(1)).unwrap_or(u64::MAX);
                let deadline = checked_lease_deadline(pre_rtt, Duration::from_millis(effective_ms));
                Ok(Some(LeaderLease {
                    role: r,
                    candidate_id: c,
                    term: term as u64,
                    expires_at: Some(deadline),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn get_leader<'a>(&'a self, role: &'a str) -> CoordinationFuture<'a, Option<LeaderLease>> {
        let r = role.to_string();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            let leader_key = self.leader_key(&r);
            let val: Option<String> = redis::cmd("GET")
                .arg(&leader_key)
                .query_async(&mut *conn)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            match val {
                Some(s) => Ok(Some(parse_leader_value(&s, r)?)),
                None => Ok(None),
            }
        })
    }

    fn resign<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        term: u64,
    ) -> CoordinationFuture<'a, bool> {
        let r = role.to_string();
        let c = candidate_id.to_string();
        let term = i64::try_from(term).unwrap_or(i64::MAX);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            let leader_key = self.leader_key(&r);

            let result: i64 = RESIGN_LEADER_SCRIPT
                .key(&leader_key)
                .arg(&c)
                .arg(term)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            Ok(result == 1)
        })
    }
}

fn parse_leader_value(s: &str, role: String) -> Result<LeaderLease, CoordinationError> {
    let Some((len_str, rest)) = s.split_once(':') else {
        return Err(CoordinationError::Backend(format!(
            "malformed leader payload for role '{role}'"
        )));
    };
    let len = len_str.parse::<usize>().map_err(|err| {
        CoordinationError::Backend(format!(
            "invalid leader payload length for role '{role}': {err}"
        ))
    })?;
    // Why: `len` is a byte length from Lua's `string.len`; check both the `:` separator
    // byte AND `rest.is_char_boundary(len)` before slicing `&rest[..len]` so corrupted
    // non-ASCII UTF-8 payloads (e.g. `"1:é:1"`) return an error instead of panicking (`RC-23`).
    if rest.as_bytes().get(len) != Some(&b':') || !rest.is_char_boundary(len) {
        return Err(CoordinationError::Backend(format!(
            "malformed leader payload boundary for role '{role}'"
        )));
    }
    let term = rest[len + 1..].parse::<u64>().map_err(|err| {
        CoordinationError::Backend(format!("invalid leader term for role '{role}': {err}"))
    })?;
    Ok(LeaderLease {
        role,
        candidate_id: rest[..len].to_string(),
        term,
        expires_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract_hash_tag(key: &str) -> Option<&str> {
        let start = key.find('{')?;
        let rest = &key[start + 1..];
        let end = rest.find('}')?;
        (end > 0).then_some(&rest[..end])
    }

    #[test]
    fn leader_and_term_keys_are_disjoint_across_prefixes_and_non_empty_hash_tag() {
        let pool = RedisPool::from_url("redis://127.0.0.1:6379").expect("pool");
        let app = RedisLeaderElector::new(pool.clone())
            .try_with_prefix("app:")
            .expect("valid prefix");
        let app_term = RedisLeaderElector::new(pool)
            .try_with_prefix("app:term:")
            .expect("valid prefix");

        assert_ne!(
            app.term_key("r"),
            app_term.leader_key("r"),
            "app: term_key must never collide with app:term: leader_key"
        );

        let keys = [
            app.leader_key("r"),
            app.term_key("r"),
            app_term.leader_key("r"),
            app_term.term_key("r"),
        ];
        for i in 0..keys.len() {
            for j in (i + 1)..keys.len() {
                assert_ne!(keys[i], keys[j], "keys must never collide: {keys:?}");
            }
        }
        assert_eq!(
            extract_hash_tag(&keys[0]),
            extract_hash_tag(&keys[1]),
            "leader and term keys must share a Redis Cluster hash tag"
        );

        let empty_leader = app.leader_key("");
        let empty_term = app.term_key("");
        let tag_l = extract_hash_tag(&empty_leader);
        let tag_t = extract_hash_tag(&empty_term);
        assert!(
            tag_l.is_some(),
            "empty role must still produce a non-empty hash tag: {empty_leader}"
        );
        assert_eq!(
            tag_l, tag_t,
            "empty role leader and term keys must share the same non-empty hash tag"
        );
    }

    #[test]
    fn parse_leader_value_rejects_non_char_boundary_utf8_without_panicking() {
        // `"é"` is 2 UTF-8 bytes; byte index 1 is mid-character and previously panicked.
        assert!(parse_leader_value("1:é:1", "scheduler".to_string()).is_err());

        // Valid multi-byte UTF-8 candidate with accurate byte length parses cleanly.
        let lease =
            parse_leader_value("2:é:7", "scheduler".to_string()).expect("valid utf8 leader");
        assert_eq!(lease.candidate_id, "é");
        assert_eq!(lease.term, 7);
    }
}
