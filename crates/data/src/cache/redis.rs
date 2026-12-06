//! Production Redis cache backend using deadpool-redis.
//!
//! Provides:
//! - Connection-pooled asynchronous Redis communication via deadpool-redis
//! - Key-value storage with optional millisecond TTL (`SET ... PX`)
//! - Redis Set-based tag invalidation (`SADD tag:<tag> <key>` + batch deletion)
//! - Namespace isolation and health ping checks

use std::fmt::Debug;
use std::sync::LazyLock;
use std::time::Duration;

use crate::cache::backend::{BoxFuture, CacheBackend};
use crate::cache::error::CacheError;
use crate::redis::{RedisNamespace, RedisPool};

/// Production Redis-backed implementation of [`CacheBackend`].
#[derive(Clone)]
pub struct RedisCacheBackend {
    pool: RedisPool,
    namespace: RedisNamespace,
}

impl Debug for RedisCacheBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisCacheBackend")
            .field("namespace", &self.namespace)
            .finish()
    }
}

/// Chunk size for `SSCAN` + pipelined `UNLINK` during tag invalidation (`RC-22`).
const TAG_INVALIDATION_SCAN_COUNT: usize = 256;

/// Version marker for the value envelope: a generation followed by the payload.
///
/// Why: the generation used to live in a sibling key, but Redis `maxmemory` can evict that
/// key independently of the value. Embedding both in one string means an eviction (or TTL)
/// always removes them together, so tag invalidation can never see a stale generation for a
/// live value or a live generation for a missing value.
const VALUE_ENVELOPE_PREFIX: &[u8] = b"RUME1";

/// Length of the generation (uuid v4 simple hex) stored after the envelope prefix.
const GENERATION_LEN: usize = 32;

/// Header length of an enveloped value: `RUME1` plus the generation.
const VALUE_ENVELOPE_HEADER_LEN: usize = VALUE_ENVELOPE_PREFIX.len() + GENERATION_LEN;

/// O(1) Lua script that atomically detaches a tag set into a fresh staging key and records it
/// in the per-tag pending set so a crash mid-drain can resume. All keys are declared in `KEYS`
/// and share the backend's `{...}` cluster hash tag so it never triggers `CROSSSLOT` or blocks
/// Redis with `SMEMBERS` + `DEL` (`RC-22`).
const DETACH_TAG_SCRIPT_SRC: &str = r#"
    local created = 0
    if redis.call('EXISTS', KEYS[1]) == 1 then
        redis.call('RENAME', KEYS[1], KEYS[4])
        redis.call('SADD', KEYS[3], KEYS[4])
        -- Why: the staging key is drained client-side, which can be cancelled or
        -- fail mid-way. Persisting it (and remembering it in KEYS[3]) until the
        -- drain completes guarantees no tagged key is stranded.
        redis.call('PERSIST', KEYS[4])
        created = 1
    end
    redis.call('UNLINK', KEYS[2])
    return created
"#;

static DETACH_TAG_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(DETACH_TAG_SCRIPT_SRC));

/// Forgets a fully drained staging key: removes it from the pending set and unlinks it.
const CLEANUP_STAGING_SCRIPT_SRC: &str = r#"
    redis.call('SREM', KEYS[1], KEYS[2])
    redis.call('UNLINK', KEYS[2])
    return 1
"#;

static CLEANUP_STAGING_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(CLEANUP_STAGING_SCRIPT_SRC));

/// Atomically validates each tag member's generation and unlinks stale values.
///
/// `KEYS` holds value keys and `ARGV` the generation each member was tagged with (`''` for
/// legacy members). The generation is read from the value's envelope inside the same script
/// that deletes it, closing the check-then-delete race: a value overwritten in between
/// carries a new generation and survives.
const INVALIDATE_TAG_MEMBERS_SCRIPT_SRC: &str = r#"
    local deleted = {}
    for i = 1, #KEYS do
        local value_key = KEYS[i]
        local expected = ARGV[i]
        local raw = redis.call('GET', value_key)
        local still_current
        if raw == false then
            still_current = false
        elseif string.sub(raw, 1, 5) == 'RUME1' then
            local current = string.sub(raw, 6, 37)
            still_current = (expected ~= '' and current == expected)
        else
            -- Legacy value without an envelope: only an untagged member matches.
            still_current = (expected == '')
        end
        if still_current then
            -- Only report the value when this script actually removed it: an
            -- already-expired legacy member must not count as deleted.
            local removed = redis.call('UNLINK', value_key)
            if removed > 0 then
                table.insert(deleted, value_key)
            end
        end
    end
    return deleted
"#;

static INVALIDATE_TAG_MEMBERS_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(INVALIDATE_TAG_MEMBERS_SCRIPT_SRC));

const SET_WITH_TAGS_SCRIPT_SRC: &str = r#"
    for i = 2, #KEYS, 2 do
        local tk = KEYS[i]
        local pk = KEYS[i + 1]
        if tk == KEYS[1] or pk == KEYS[1] then
            return redis.error_reply('WRONGTYPE value key collides with a tag key')
        end
        local tt = redis.call('TYPE', tk)['ok']
        if tt ~= 'none' and tt ~= 'set' then
            return redis.error_reply('WRONGTYPE tag key is not a set')
        end
        local pt = redis.call('TYPE', pk)['ok']
        if pt ~= 'none' and pt ~= 'string' then
            return redis.error_reply('WRONGTYPE tag persist key is not a string')
        end
    end
    local old = redis.call('GET', KEYS[1])
    local old_gen = false
    if old and string.sub(old, 1, 5) == 'RUME1' then
        old_gen = string.sub(old, 6, 37)
    end
    local val_ttl = tonumber(ARGV[2])
    if val_ttl < 0 then
        redis.call('SET', KEYS[1], ARGV[1])
    else
        redis.call('SET', KEYS[1], ARGV[1], 'PX', val_ttl)
    end
    local member = KEYS[1] .. '|' .. ARGV[4]
    local tag_ttl = tonumber(ARGV[3])
    for i = 2, #KEYS, 2 do
        local tk = KEYS[i]
        local pk = KEYS[i + 1]
        -- Why: an overwrite would otherwise leave the previous `key|old_gen` member in
        -- every tag set it was written to, so tag sets grow forever with dead members.
        if old_gen and old_gen ~= ARGV[4] then
            redis.call('SREM', tk, KEYS[1] .. '|' .. old_gen)
        end
        redis.call('SADD', tk, member)
        if tag_ttl < 0 then
            redis.call('SET', pk, '1')
            redis.call('PERSIST', tk)
        elseif redis.call('EXISTS', pk) == 1 then
            redis.call('PERSIST', tk)
        else
            local cur = redis.call('PTTL', tk)
            if cur == -2 or cur == -1 or cur < tag_ttl then
                redis.call('PEXPIRE', tk, tag_ttl)
            end
        end
    end
    return 1
"#;

static SET_WITH_TAGS_SCRIPT: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(SET_WITH_TAGS_SCRIPT_SRC));

/// Wraps `value` with `generation` so both are stored (and evicted) as one Redis string.
fn encode_value_envelope(generation: &str, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VALUE_ENVELOPE_HEADER_LEN + value.len());
    out.extend_from_slice(VALUE_ENVELOPE_PREFIX);
    out.extend_from_slice(generation.as_bytes());
    out.extend_from_slice(value);
    out
}

/// Splits a stored value into its generation (when enveloped) and its payload.
///
/// Values written before the envelope existed carry no generation and are returned unchanged.
fn decode_value_envelope(raw: &[u8]) -> (Option<&str>, &[u8]) {
    if raw.len() >= VALUE_ENVELOPE_HEADER_LEN && raw.starts_with(VALUE_ENVELOPE_PREFIX) {
        let generation = &raw[VALUE_ENVELOPE_PREFIX.len()..VALUE_ENVELOPE_HEADER_LEN];
        if let Ok(generation) = std::str::from_utf8(generation) {
            return (Some(generation), &raw[VALUE_ENVELOPE_HEADER_LEN..]);
        }
    }
    (None, raw)
}

impl RedisCacheBackend {
    /// Creates a new Redis cache backend from a connection URL (e.g. `"redis://127.0.0.1:6379"`).
    pub fn new(url: &str) -> Result<Self, CacheError> {
        let pool = RedisPool::from_url(url).map_err(|e| CacheError::Backend(e.to_string()))?;
        let namespace =
            RedisNamespace::new("rume:cache").map_err(|e| CacheError::Backend(e.to_string()))?;

        Ok(Self { pool, namespace })
    }

    /// Creates a Redis cache backend from an existing [`RedisPool`].
    pub fn from_pool(pool: RedisPool) -> Self {
        let namespace =
            RedisNamespace::new("rume:cache").expect("the built-in cache namespace is valid");
        Self { pool, namespace }
    }

    /// Configures a custom key namespace for cache isolation.
    pub fn with_namespace(mut self, namespace: RedisNamespace) -> Self {
        self.namespace = namespace;
        self
    }

    /// Configures a custom key prefix for cache namespace isolation.
    ///
    /// If the prefix already carries a `{...}` Cluster hash tag, that tag becomes the
    /// namespace; otherwise the trimmed prefix is used. Invalid prefixes return an error
    /// instead of silently keeping the default namespace.
    pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, CacheError> {
        self.namespace = RedisNamespace::from_prefixed(prefix)
            .map_err(|e| CacheError::Backend(e.to_string()))?;
        Ok(self)
    }

    /// Returns a reference to the underlying connection pool.
    pub fn pool(&self) -> &RedisPool {
        &self.pool
    }

    /// Returns the validated key namespace.
    pub fn namespace(&self) -> &RedisNamespace {
        &self.namespace
    }

    fn prefixed_key(&self, key: &str) -> String {
        // Why: separate value keys (`{prefix}val:{key}`) and tag set keys
        // (`{prefix}tag:{tag}`) into disjoint subspaces so a user key like
        // `"tag:users"` can never collide with tag set `"users"` (`RC-06`).
        self.namespace.namespace_scoped("val", key)
    }

    fn tag_set_key(&self, tag: &str) -> String {
        self.namespace.namespace_scoped("tag", tag)
    }

    fn tag_evict_key(&self, tag: &str, token: &str) -> String {
        self.namespace
            .namespace_scoped("tag_evict", &format!("{tag}:{token}"))
    }

    /// Set of staging keys for `tag` that still need draining (written before a drain finished).
    fn tag_evict_pending_key(&self, tag: &str) -> String {
        // Why: `tag_evict:<tag>:pending` shares the `tag_evict:<tag>:` prefix with staging keys,
        // so the existing `tag_evict:` clear-prefix pattern reclaims it too. Staging tokens are
        // uuid hex, so they can never collide with `pending`.
        self.namespace
            .namespace_scoped("tag_evict", &format!("{tag}:pending"))
    }

    fn tag_persist_key(&self, tag: &str) -> String {
        // Why: place persist markers in a disjoint `tag_persist:` subspace rather than
        // `tag:<t>:persist` so a user tag literally named `"foo:persist"` can never
        // collide with the persist marker for tag `"foo"` and trigger `WRONGTYPE` (`RC-23`).
        self.namespace.namespace_scoped("tag_persist", tag)
    }

    /// Splits a tag-set member (`<value key>|<generation>`) back into its parts.
    fn split_tag_member(&self, member: &str) -> (String, Option<String>) {
        let val_prefix = format!("{{{}}}:val:", self.namespace.prefix());
        match member.rsplit_once('|') {
            Some((value_key, generation)) if value_key.starts_with(&val_prefix) => {
                (value_key.to_string(), Some(generation.to_string()))
            }
            _ => (member.to_string(), None),
        }
    }

    fn clear_pattern(&self) -> String {
        format!("{{{}}}:*", escape_redis_glob(self.namespace.prefix()))
    }

    fn clear_prefix_patterns(&self, prefix: &str) -> [String; 5] {
        let escaped_base = format!("{{{}}}:", escape_redis_glob(self.namespace.prefix()));
        let escaped_ns = escape_redis_glob(prefix);
        [
            format!("{escaped_base}val:{escaped_ns}*"),
            format!("{escaped_base}gen:{escaped_ns}*"),
            format!("{escaped_base}tag:{escaped_ns}*"),
            format!("{escaped_base}tag_persist:{escaped_ns}*"),
            format!("{escaped_base}tag_evict:{escaped_ns}*"),
        ]
    }

    async fn scan_and_delete(
        conn: &mut crate::redis::RedisConnection,
        pattern: &str,
    ) -> Result<(), CacheError> {
        let mut cursor: u64 = 0;
        loop {
            let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(pattern)
                .arg("COUNT")
                .arg(100)
                .query_async(&mut **conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            if !keys.is_empty() {
                let mut unlink_cmd = redis::cmd("UNLINK");
                for k in &keys {
                    unlink_cmd.arg(k);
                }
                unlink_cmd
                    .query_async::<()>(&mut **conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;
            }

            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Drains every staging key recorded in `pending_key`, then forgets it.
    ///
    /// A staging key is removed from the pending set only after its drain completes, so a
    /// crash (or cancellation) leaves it registered for the next invalidation of the tag.
    /// Concurrent drainers are safe: members are validated against the value's envelope in
    /// one atomic script, and a drainer only unlinks a staging key after scanning it fully.
    async fn drain_pending(
        &self,
        conn: &mut crate::redis::RedisConnection,
        pending_key: &str,
        deleted: &mut Vec<String>,
    ) -> Result<(), CacheError> {
        let staging_keys: Vec<String> = redis::cmd("SMEMBERS")
            .arg(pending_key)
            .query_async(&mut **conn)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        for staging_key in staging_keys {
            self.drain_staging(conn, &staging_key, deleted).await?;
            let _: i32 = CLEANUP_STAGING_SCRIPT
                .key(pending_key)
                .key(&staging_key)
                .invoke_async(&mut **conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;
        }
        Ok(())
    }

    /// Scans one detached tag set and evicts the values whose generation still matches.
    async fn drain_staging(
        &self,
        conn: &mut crate::redis::RedisConnection,
        staging_key: &str,
        deleted: &mut Vec<String>,
    ) -> Result<(), CacheError> {
        let val_prefix = format!("{{{}}}:val:", self.namespace.prefix());
        let mut seen = std::collections::HashSet::new();
        let mut cursor: u64 = 0;

        loop {
            let (next_cursor, members): (u64, Vec<String>) = redis::cmd("SSCAN")
                .arg(staging_key)
                .arg(cursor)
                .arg("COUNT")
                .arg(TAG_INVALIDATION_SCAN_COUNT)
                .query_async(&mut **conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            let batch: Vec<String> = members
                .into_iter()
                .filter(|m| seen.insert(m.clone()))
                .collect();

            if !batch.is_empty() {
                // Why: the generation check and the UNLINK must be one atomic script. Two
                // round trips let a concurrent overwrite (new generation, new tags) land in
                // between and be evicted by the stale invalidation.
                let mut invalidate = INVALIDATE_TAG_MEMBERS_SCRIPT.prepare_invoke();
                for member in &batch {
                    let (value_key, member_gen) = self.split_tag_member(member);
                    invalidate
                        .key(&value_key)
                        .arg(member_gen.as_deref().unwrap_or(""));
                }
                let deleted_keys: Vec<String> = invalidate
                    .invoke_async(&mut **conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;
                for member_key in deleted_keys {
                    let logical = member_key
                        .strip_prefix(&val_prefix)
                        .unwrap_or(&member_key)
                        .to_string();
                    deleted.push(logical);
                }
            }

            cursor = next_cursor;
            if cursor == 0 {
                break;
            }
        }
        Ok(())
    }
}

/// Upper bound on millisecond TTLs sent to Redis (`i64::MAX / 2` ≈ 146 million years).
///
/// Why: clamping before casting to `i64` guarantees `val_ttl_arg` and `tag_ttl_arg`
/// stay strictly positive for any `Some(Duration)` and never wrap negative to trigger
/// the Lua `if tag_ttl < 0 then PERSIST` branch (`RC-23`).
const MAX_REDIS_TTL_MS: i64 = i64::MAX / 2;

fn clamp_redis_ttl_ms(ttl: Duration) -> i64 {
    ttl.as_millis().clamp(1, MAX_REDIS_TTL_MS as u128) as i64
}

fn redis_ttl_args(ttl: Option<Duration>) -> (i64, i64) {
    match ttl {
        Some(t) => {
            let val_ms = clamp_redis_ttl_ms(t);
            let tag_ms = val_ms.saturating_add(3_600_000).min(MAX_REDIS_TTL_MS);
            (val_ms, tag_ms)
        }
        None => (-1, -1),
    }
}

/// Escapes Redis `SCAN MATCH` glob metacharacters (`*`, `?`, `[`, `]`, `\`).
fn escape_redis_glob(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

impl CacheBackend for RedisCacheBackend {
    fn get(&self, key: &str) -> BoxFuture<'_, Result<Option<Vec<u8>>, CacheError>> {
        let k = self.prefixed_key(key);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            let val: Option<Vec<u8>> = redis::cmd("GET")
                .arg(&k)
                .query_async(&mut *conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Ok(val.map(|raw| decode_value_envelope(&raw).1.to_vec()))
        })
    }

    fn set(
        &self,
        key: &str,
        value: Vec<u8>,
        ttl: Option<Duration>,
    ) -> BoxFuture<'_, Result<(), CacheError>> {
        let k = self.prefixed_key(key);
        let generation = rume_foundation::id::uuid_v4().simple().to_string();
        let envelope = encode_value_envelope(&generation, &value);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            let mut cmd = redis::cmd("SET");
            cmd.arg(&k).arg(&envelope);
            if let Some(ttl) = ttl {
                cmd.arg("PX").arg(clamp_redis_ttl_ms(ttl));
            }
            cmd.query_async::<()>(&mut *conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Ok(())
        })
    }

    fn set_with_tags(
        &self,
        key: &str,
        value: Vec<u8>,
        tags: &[&str],
        ttl: Option<Duration>,
    ) -> BoxFuture<'_, Result<(), CacheError>> {
        let k = self.prefixed_key(key);
        let generation = rume_foundation::id::uuid_v4().simple().to_string();
        let envelope = encode_value_envelope(&generation, &value);
        let tag_key_pairs: Vec<(String, String)> = tags
            .iter()
            .map(|t| (self.tag_set_key(t), self.tag_persist_key(t)))
            .collect();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            if tag_key_pairs.is_empty() {
                let mut cmd = redis::cmd("SET");
                cmd.arg(&k).arg(&envelope);
                if let Some(ttl) = ttl {
                    cmd.arg("PX").arg(clamp_redis_ttl_ms(ttl));
                }
                cmd.query_async::<()>(&mut *conn)
                    .await
                    .map_err(|e| CacheError::Backend(e.to_string()))?;
                return Ok(());
            }

            // Why: publish the value and all of its tag memberships + tag TTL updates inside
            // one atomic Lua script so cancelling the Rust future mid-flight can never leave
            // an untagged value visible in Redis that `invalidate_tag` would miss.
            //
            // Why: validate every key's role and Redis type BEFORE the first write. Redis does
            // not undo a `SET` when a later `SADD` fails with WRONGTYPE, so a tag key that
            // already holds a string would leave the value written but untagged; the next
            // leader would then read it as a hit and report success without tag membership.
            // Missing tag sets and existing sets stay valid.
            let (val_ttl_arg, tag_ttl_arg) = redis_ttl_args(ttl);

            let mut invocation = SET_WITH_TAGS_SCRIPT.prepare_invoke();
            invocation.key(&k);
            for (tk, persist_key) in &tag_key_pairs {
                invocation.key(tk).key(persist_key);
            }
            invocation
                .arg(&envelope)
                .arg(val_ttl_arg)
                .arg(tag_ttl_arg)
                .arg(&generation)
                .invoke_async::<()>(&mut *conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Ok(())
        })
    }

    fn delete(&self, key: &str) -> BoxFuture<'_, Result<bool, CacheError>> {
        let k = self.prefixed_key(key);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            let affected: u64 = redis::cmd("DEL")
                .arg(&k)
                .query_async(&mut conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Ok(affected > 0)
        })
    }

    fn exists(&self, key: &str) -> BoxFuture<'_, Result<bool, CacheError>> {
        let k = self.prefixed_key(key);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            let exists: bool = redis::cmd("EXISTS")
                .arg(&k)
                .query_async(&mut *conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Ok(exists)
        })
    }

    fn invalidate_tag_keys(&self, tag: &str) -> BoxFuture<'_, Result<Vec<String>, CacheError>> {
        let tk = self.tag_set_key(tag);
        let staging_key =
            self.tag_evict_key(tag, &rume_foundation::id::uuid_v4().simple().to_string());
        let persist_key = self.tag_persist_key(tag);
        let pending_key = self.tag_evict_pending_key(tag);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            let mut deleted = Vec::new();

            // Resume staging sets left by an earlier cancelled or crashed invalidation before
            // detaching the current tag set, so a crash can never strand tagged keys.
            self.drain_pending(&mut conn, &pending_key, &mut deleted)
                .await?;

            // Why: atomically detach the tag set in O(1) via `RENAME` inside Lua (all keys
            // declared in `KEYS` and co-located in one `{...}` cluster hash slot), then drain
            // members outside Lua via chunked `SSCAN` + pipelined `UNLINK` so tag invalidation
            // never blocks Redis with `O(N)` `SMEMBERS`/`DEL` in Lua and never triggers
            // `CROSSSLOT` on Redis Cluster (`RC-22`).
            let detached: i32 = DETACH_TAG_SCRIPT
                .key(&tk)
                .key(&persist_key)
                .key(&pending_key)
                .key(&staging_key)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            if detached == 0 {
                return Ok(deleted);
            }

            self.drain_pending(&mut conn, &pending_key, &mut deleted)
                .await?;
            Ok(deleted)
        })
    }

    fn invalidate_tag(&self, tag: &str) -> BoxFuture<'_, Result<usize, CacheError>> {
        let tag = tag.to_string();
        Box::pin(async move {
            let keys = self.invalidate_tag_keys(&tag).await?;
            Ok(keys.len())
        })
    }

    fn clear(&self) -> BoxFuture<'_, Result<(), CacheError>> {
        let pattern = self.clear_pattern();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Self::scan_and_delete(&mut conn, &pattern).await
        })
    }

    fn clear_prefix(&self, prefix: &str) -> BoxFuture<'_, Result<(), CacheError>> {
        let patterns = self.clear_prefix_patterns(prefix);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            for pattern in &patterns {
                Self::scan_and_delete(&mut conn, pattern).await?;
            }
            Ok(())
        })
    }

    fn ping(&self) -> BoxFuture<'_, Result<(), CacheError>> {
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            redis::cmd("PING")
                .query_async::<()>(&mut *conn)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_and_tag_keys_are_disjoint_and_cluster_hash_tagged() {
        fn extract_hash_tag(key: &str) -> Option<&str> {
            let start = key.find('{')? + 1;
            let end = start + key[start..].find('}')?;
            (end > start).then_some(&key[start..end])
        }

        let backend = RedisCacheBackend::new("redis://127.0.0.1:6379")
            .expect("pool")
            .try_with_prefix("rume:cache:")
            .expect("valid namespace");
        assert_ne!(
            backend.prefixed_key("tag:users"),
            backend.tag_set_key("users"),
            "value key `tag:users` must never collide with tag set key `users`"
        );
        assert_eq!(
            backend.prefixed_key("tag:users"),
            "{rume:cache}:val:tag:users"
        );
        assert_eq!(backend.tag_set_key("users"), "{rume:cache}:tag:users");
        assert_ne!(
            backend.tag_persist_key("foo"),
            backend.tag_set_key("foo:persist"),
            "tag persist key for `foo` must never collide with tag set key `foo:persist`"
        );
        assert_eq!(
            backend.tag_persist_key("foo"),
            "{rume:cache}:tag_persist:foo"
        );

        // All key subspaces share the exact same Redis Cluster `{...}` hash tag (`RC-22`).
        let keys = [
            backend.prefixed_key("k1"),
            backend.tag_set_key("users"),
            backend.tag_persist_key("users"),
            backend.tag_evict_key("users", "tok1"),
        ];
        let tag = extract_hash_tag(&keys[0]).expect("cluster hash tag required");
        for k in &keys[1..] {
            assert_eq!(extract_hash_tag(k), Some(tag));
        }

        // Detach Lua script must be O(1) without SMEMBERS or undeclared DELs.
        assert!(!DETACH_TAG_SCRIPT_SRC.contains("SMEMBERS"));
        assert!(!DETACH_TAG_SCRIPT_SRC.contains("ipairs"));
        assert!(DETACH_TAG_SCRIPT_SRC.contains("RENAME"));
        assert!(DETACH_TAG_SCRIPT_SRC.contains("UNLINK"));
    }

    #[test]
    fn tag_invalidation_script_checks_each_generation_before_unlinking() {
        let get = INVALIDATE_TAG_MEMBERS_SCRIPT_SRC
            .find("GET")
            .expect("the script reads the current generation");
        let unlink = INVALIDATE_TAG_MEMBERS_SCRIPT_SRC
            .find("UNLINK")
            .expect("the script unlinks stale values");
        assert!(
            get < unlink,
            "the generation must be read in the same atomic script as the delete"
        );
        assert!(INVALIDATE_TAG_MEMBERS_SCRIPT_SRC.contains("current == expected"));
        assert!(
            INVALIDATE_TAG_MEMBERS_SCRIPT_SRC.contains("local removed = redis.call('UNLINK'")
                && INVALIDATE_TAG_MEMBERS_SCRIPT_SRC.contains("removed > 0"),
            "the deleted-key report must reflect UNLINK's actual count"
        );
    }

    #[test]
    fn try_with_prefix_rejects_invalid_prefixes_without_falling_back() {
        let backend = RedisCacheBackend::new("redis://127.0.0.1:6379").expect("pool");
        let default = backend.namespace().clone();
        for bad in ["", ":", "a{b", "a}b", "{}"] {
            assert!(
                backend.clone().try_with_prefix(bad).is_err(),
                "prefix {bad:?} must be rejected"
            );
        }
        assert_eq!(backend.namespace(), &default);
        assert_eq!(
            backend
                .try_with_prefix("app:")
                .expect("valid prefix")
                .namespace()
                .prefix(),
            "app"
        );
    }

    #[test]
    fn glob_metacharacters_are_escaped_in_scan_patterns() {
        assert_eq!(escape_redis_glob(r"a*b?c[0]d\e"), r"a\*b\?c\[0\]d\\e");

        let backend = RedisCacheBackend::new("redis://127.0.0.1:6379")
            .expect("pool")
            .try_with_prefix("app[1]*:")
            .expect("valid namespace");
        assert_eq!(backend.clear_pattern(), r"{app\[1\]\*}:*");
        assert_eq!(
            backend.clear_prefix_patterns(r"t?a[0]\b:"),
            [
                r"{app\[1\]\*}:val:t\?a\[0\]\\b:*".to_string(),
                r"{app\[1\]\*}:gen:t\?a\[0\]\\b:*".to_string(),
                r"{app\[1\]\*}:tag:t\?a\[0\]\\b:*".to_string(),
                r"{app\[1\]\*}:tag_persist:t\?a\[0\]\\b:*".to_string(),
                r"{app\[1\]\*}:tag_evict:t\?a\[0\]\\b:*".to_string(),
            ]
        );
    }

    #[test]
    fn redis_ttl_args_clamps_large_durations_without_negative_wrap() {
        let (val_ms, tag_ms) = redis_ttl_args(Some(Duration::MAX));
        assert_eq!(val_ms, MAX_REDIS_TTL_MS);
        assert_eq!(tag_ms, MAX_REDIS_TTL_MS);
        assert!(val_ms > 0);
        assert!(tag_ms > 0);

        // Duration just above i64::MAX ms previously wrapped negative on `as i64`
        let over_i64_max = Duration::from_millis((i64::MAX as u64) + 1);
        let (val2, tag2) = redis_ttl_args(Some(over_i64_max));
        assert!(val2 > 0 && val2 <= MAX_REDIS_TTL_MS);
        assert!(tag2 > 0 && tag2 <= MAX_REDIS_TTL_MS);

        assert_eq!(redis_ttl_args(None), (-1, -1));
    }

    #[test]
    fn tag_members_carry_the_generation_and_pending_staging_keys_persist() {
        let backend = RedisCacheBackend::new("redis://127.0.0.1:6379").expect("pool");
        let value_key = backend.prefixed_key("k1");
        let member = format!("{value_key}|gen123");

        let (parsed, generation) = backend.split_tag_member(&member);
        assert_eq!(parsed, value_key);
        assert_eq!(generation.as_deref(), Some("gen123"));

        // A legacy member has no generation and still parses.
        let (legacy, generation) = backend.split_tag_member(&value_key);
        assert_eq!(legacy, value_key);
        assert_eq!(generation, None);

        // Why: a staging key must survive a crash mid-drain, so it is persisted and tracked in
        // the pending set instead of expiring on a TTL.
        assert!(
            DETACH_TAG_SCRIPT_SRC.contains("PERSIST"),
            "the staging key must not expire before it is drained"
        );
        assert!(DETACH_TAG_SCRIPT_SRC.contains("SADD"));
        assert!(
            CLEANUP_STAGING_SCRIPT_SRC.contains("SREM")
                && CLEANUP_STAGING_SCRIPT_SRC.contains("UNLINK"),
            "a drained staging key must leave the pending set and be unlinked"
        );
        assert_eq!(
            backend.tag_evict_pending_key("users"),
            "{rume:cache}:tag_evict:users:pending"
        );
    }

    #[test]
    fn value_envelope_round_trips_and_tolerates_legacy_values() {
        let generation = "0123456789abcdef0123456789abcdef";
        let envelope = encode_value_envelope(generation, b"payload");
        let (decoded_gen, payload) = decode_value_envelope(&envelope);
        assert_eq!(decoded_gen, Some(generation));
        assert_eq!(payload, b"payload");

        // Legacy values (and short/malformed envelopes) are returned untouched.
        for raw in [
            b"payload".as_slice(),
            b"RUME1short".as_slice(),
            b"RUME1".as_slice(),
        ] {
            let (decoded_gen, payload) = decode_value_envelope(raw);
            assert_eq!(decoded_gen, None);
            assert_eq!(payload, raw);
        }
    }
}
