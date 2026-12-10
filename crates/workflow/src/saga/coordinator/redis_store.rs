//! Redis-backed durable [`SagaStore`] using atomic Lua CAS and claim leases.

use std::fmt::Debug;
use std::sync::LazyLock;
use std::time::Duration;

use rume_data::coordination::lock::conservative_lease_deadline;
use rume_data::redis::{RedisNamespace, RedisPool};

use super::BoxFuture;
use super::store::{SagaRecord, SagaStore};
use crate::saga::error::SagaError;

/// Maximum number of saga record keys fetched per `MGET` round-trip in `list_incomplete` (`RC-23`).
const MGET_BATCH_SIZE: usize = 500;
/// `SSCAN` page size when draining the `incomplete` index.
const INCOMPLETE_SCAN_COUNT: usize = 256;
/// Upper bound on IDs collected by one `list_incomplete` sweep, so a huge index cannot
/// be loaded into memory in a single call (the next sweep resumes from the rest).
const MAX_INCOMPLETE_IDS: usize = 10_000;

/// Clamps a lease TTL in milliseconds so `now_ms + ttl` can never overflow `BIGINT`.
fn clamp_ttl_ms(ttl: Duration) -> i64 {
    i64::try_from(conservative_lease_deadline(ttl).0)
        .unwrap_or(i64::MAX)
        .min(i64::MAX / 2)
}

static CAS_SAVE: LazyLock<redis::Script> = LazyLock::new(|| redis::Script::new(CAS_SAVE_LUA));
static ACQUIRE_CLAIM: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(ACQUIRE_CLAIM_LUA));
static RENEW_CLAIM: LazyLock<redis::Script> = LazyLock::new(|| redis::Script::new(RENEW_CLAIM_LUA));
static RELEASE_CLAIM: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(RELEASE_CLAIM_LUA));

/// Why check the record first: a claim on a non-existent saga must fail, like
/// the SQL store's `UPDATE ... WHERE saga_id` (which affects zero rows) and the
/// in-memory store. Otherwise a typo'd or foreign-tenant id silently mints a
/// claim key.
const ACQUIRE_CLAIM_LUA: &str = r#"
if redis.call('EXISTS', KEYS[1]) == 0 then
    return nil
end
return redis.call('SET', KEYS[2], ARGV[1], 'NX', 'PX', ARGV[2])
"#;

const CAS_SAVE_LUA: &str = r#"
local raw = redis.call('GET', KEYS[1])
local current_version = 0
if raw then
    local ok, decoded = pcall(cjson.decode, raw)
    if not ok or type(decoded) ~= 'table' then
        return {-1, 0}
    end
    current_version = tonumber(decoded.version) or 0
end
if current_version ~= tonumber(ARGV[1]) then
    return {0, current_version}
end
if ARGV[5] ~= '' then
    if tonumber(ARGV[1]) > 0 then
        if redis.call('GET', KEYS[3]) ~= ARGV[5] then
            return {-2, current_version}
        end
    else
        local claim_ttl_ms = tonumber(ARGV[7]) or 60000
        if not redis.call('SET', KEYS[3], ARGV[5], 'NX', 'PX', claim_ttl_ms) then
            return {-2, current_version}
        end
    end
else
    -- Why: a claim-less save must never overwrite a saga that another worker
    -- currently owns; the claim key only exists while the lease is held.
    if redis.call('EXISTS', KEYS[3]) == 1 then
        return {-2, current_version}
    end
end
if ARGV[4] == '1' then
    local ttl_ms = tonumber(ARGV[6]) or 0
    if ttl_ms > 0 then
        redis.call('SET', KEYS[1], ARGV[2], 'PX', ttl_ms)
    else
        redis.call('SET', KEYS[1], ARGV[2])
    end
    redis.call('SREM', KEYS[2], ARGV[3])
else
    redis.call('SET', KEYS[1], ARGV[2])
    redis.call('SADD', KEYS[2], ARGV[3])
end
return {1, current_version}
"#;

const RENEW_CLAIM_LUA: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
    return redis.call('PEXPIRE', KEYS[1], tonumber(ARGV[2]))
end
return 0
"#;

const RELEASE_CLAIM_LUA: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
    return redis.call('DEL', KEYS[1])
end
return 0
"#;

/// Durable Redis-backed [`SagaStore`].
#[derive(Clone)]
pub struct RedisSagaStore {
    pool: RedisPool,
    namespace: RedisNamespace,
    claim_ttl: Duration,
    terminal_ttl: Option<Duration>,
}

impl Debug for RedisSagaStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisSagaStore")
            .field("namespace", &self.namespace)
            .field("claim_ttl", &self.claim_ttl)
            .field("terminal_ttl", &self.terminal_ttl)
            .finish_non_exhaustive()
    }
}

impl RedisSagaStore {
    /// Creates a new [`RedisSagaStore`] with a 60-second default claim lease TTL.
    pub fn new(pool: RedisPool) -> Self {
        Self {
            pool,
            namespace: RedisNamespace::new("rume:saga")
                .expect("the built-in saga namespace is valid"),
            claim_ttl: Duration::from_secs(60),
            terminal_ttl: None,
        }
    }

    /// Configures a custom key namespace.
    pub fn with_namespace(mut self, namespace: RedisNamespace) -> Self {
        self.namespace = namespace;
        self
    }

    /// Configures a custom key prefix, validating it as a [`RedisNamespace`].
    pub fn try_with_prefix(mut self, prefix: impl Into<String>) -> Result<Self, SagaError> {
        self.namespace =
            RedisNamespace::from_prefixed(prefix).map_err(|err| storage_err(None, err))?;
        Ok(self)
    }

    /// Sets the execution claim lease TTL.
    pub fn with_claim_ttl(mut self, ttl: Duration) -> Self {
        self.claim_ttl = ttl;
        self
    }

    /// Configures an optional TTL applied to terminal (`Success`, `Compensated`,
    /// `CompensationFailed`) saga records so completed history expires automatically.
    ///
    /// # Replay risk
    ///
    /// Once a terminal record expires, its version history is gone: a later
    /// `create_and_claim_record` with the same `saga_id` sees a missing record (version 0)
    /// and can start the saga again. Only enable this when saga IDs are unique per
    /// execution (e.g. UUIDs) or when re-running a completed saga is acceptable.
    pub fn with_terminal_ttl(mut self, ttl: Duration) -> Self {
        self.terminal_ttl = Some(ttl);
        self
    }

    /// Returns a reference to the underlying Redis pool.
    pub fn pool(&self) -> &RedisPool {
        &self.pool
    }

    fn record_key(&self, saga_id: &str) -> String {
        self.namespace.member(&format!("record:{saga_id}"))
    }

    fn claim_key(&self, saga_id: &str) -> String {
        self.namespace.member(&format!("claim:{saga_id}"))
    }

    fn incomplete_set_key(&self) -> String {
        self.namespace.member("incomplete")
    }
}

fn storage_err(saga_id: Option<&str>, err: impl std::fmt::Display) -> SagaError {
    SagaError::Storage {
        saga_id: saga_id.map(str::to_string),
        message: err.to_string(),
    }
}

impl SagaStore for RedisSagaStore {
    fn save_record_cas(
        &self,
        record: &SagaRecord,
        expected_version: u64,
    ) -> BoxFuture<'_, Result<(), SagaError>> {
        self.save_record_cas_with_claim(record, expected_version, None)
    }

    fn save_record_cas_with_claim(
        &self,
        record: &SagaRecord,
        expected_version: u64,
        claim_token: Option<&str>,
    ) -> BoxFuture<'_, Result<(), SagaError>> {
        let record = record.clone();
        let claim_token = claim_token.unwrap_or("").to_string();
        let terminal_ttl_ms = self.terminal_ttl.map(clamp_ttl_ms).unwrap_or(0);
        let claim_ttl_ms = clamp_ttl_ms(self.claim_ttl);
        Box::pin(async move {
            let payload = serde_json::to_string(&record)
                .map_err(|e| storage_err(Some(&record.saga_id), e))?;
            let is_terminal = if record.status.is_terminal() {
                "1"
            } else {
                "0"
            };

            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| storage_err(Some(&record.saga_id), e))?;

            let (ok, current_version): (i32, u64) = CAS_SAVE
                .key(self.record_key(&record.saga_id))
                .key(self.incomplete_set_key())
                .key(self.claim_key(&record.saga_id))
                .arg(expected_version)
                .arg(payload)
                .arg(&record.saga_id)
                .arg(is_terminal)
                .arg(&claim_token)
                .arg(terminal_ttl_ms)
                .arg(claim_ttl_ms)
                .invoke_async(&mut conn)
                .await
                .map_err(|e| storage_err(Some(&record.saga_id), e))?;

            match ok {
                1 => Ok(()),
                -1 => Err(SagaError::Storage {
                    saga_id: Some(record.saga_id),
                    message: "corrupt saga record JSON in Redis".into(),
                }),
                -2 => Err(SagaError::Storage {
                    saga_id: Some(record.saga_id),
                    message: "saga execution claim mismatch".into(),
                }),
                _ => Err(SagaError::Storage {
                    saga_id: Some(record.saga_id),
                    message: format!(
                        "saga version conflict: expected version {expected_version}, found {current_version}"
                    ),
                }),
            }
        })
    }

    fn create_and_claim_record<'a>(
        &'a self,
        record: &'a SagaRecord,
    ) -> BoxFuture<'a, Result<String, SagaError>> {
        let token = rume_foundation::id::uuid_v4().to_string();
        Box::pin(async move {
            self.save_record_cas_with_claim(record, 0, Some(&token))
                .await?;
            Ok(token)
        })
    }

    fn load_record(&self, saga_id: &str) -> BoxFuture<'_, Result<Option<SagaRecord>, SagaError>> {
        let saga_id = saga_id.to_string();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            let raw: Option<String> = redis::cmd("GET")
                .arg(self.record_key(&saga_id))
                .query_async(&mut conn)
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            raw.map(|json| serde_json::from_str::<SagaRecord>(&json))
                .transpose()
                .map_err(|e| storage_err(Some(&saga_id), e))
        })
    }

    fn list_incomplete(&self) -> BoxFuture<'_, Result<Vec<SagaRecord>, SagaError>> {
        Box::pin(async move {
            let mut conn = self.pool.get().await.map_err(|e| storage_err(None, e))?;

            let mut ids: Vec<String> = Vec::new();
            let mut cursor: u64 = 0;
            'scan: loop {
                let (next_cursor, page): (u64, Vec<String>) = redis::cmd("SSCAN")
                    .arg(self.incomplete_set_key())
                    .arg(cursor)
                    .arg("COUNT")
                    .arg(INCOMPLETE_SCAN_COUNT)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| storage_err(None, e))?;
                for id in page {
                    ids.push(id);
                    if ids.len() >= MAX_INCOMPLETE_IDS {
                        break 'scan;
                    }
                }
                cursor = next_cursor;
                if cursor == 0 {
                    break;
                }
            }

            if ids.is_empty() {
                return Ok(Vec::new());
            }

            let mut records = Vec::new();
            for id_chunk in ids.chunks(MGET_BATCH_SIZE) {
                let keys: Vec<String> = id_chunk.iter().map(|id| self.record_key(id)).collect();
                let values: Vec<Option<String>> = redis::cmd("MGET")
                    .arg(&keys)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| storage_err(None, e))?;

                // Why: a record key can be evicted or expire (terminal TTL, `maxmemory`)
                // while its ID stays in the index. Prune those zombies so later sweeps do
                // not keep re-fetching missing keys forever.
                let zombies: Vec<&String> = id_chunk
                    .iter()
                    .zip(values.iter())
                    .filter(|(_, value)| value.is_none())
                    .map(|(id, _)| id)
                    .collect();
                if !zombies.is_empty()
                    && let Err(err) = redis::cmd("SREM")
                        .arg(self.incomplete_set_key())
                        .arg(&zombies)
                        .query_async::<i64>(&mut conn)
                        .await
                {
                    tracing::warn!(error = %err, "failed to prune zombie saga ids from incomplete index");
                }

                records.extend(parse_incomplete_batch(id_chunk, values));
            }
            records.sort_by_key(|r| r.updated_at);
            Ok(records)
        })
    }

    fn try_acquire_execution(&self, saga_id: &str) -> BoxFuture<'_, Result<String, SagaError>> {
        let saga_id = saga_id.to_string();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            let token = rume_foundation::id::uuid_v4().to_string();
            let ttl_ms = clamp_ttl_ms(self.claim_ttl);

            let acquired: Option<String> = ACQUIRE_CLAIM
                .key(self.record_key(&saga_id))
                .key(self.claim_key(&saga_id))
                .arg(&token)
                .arg(ttl_ms)
                .invoke_async(&mut conn)
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            if acquired.is_none() {
                return Err(SagaError::Storage {
                    saga_id: Some(saga_id),
                    message: "saga execution already claimed by another worker".into(),
                });
            }
            Ok(token)
        })
    }

    fn renew_execution(
        &self,
        saga_id: &str,
        claim_token: &str,
    ) -> BoxFuture<'_, Result<bool, SagaError>> {
        let saga_id = saga_id.to_string();
        let claim_token = claim_token.to_string();
        let ttl_ms = clamp_ttl_ms(self.claim_ttl);
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            let renewed: i32 = RENEW_CLAIM
                .key(self.claim_key(&saga_id))
                .arg(&claim_token)
                .arg(ttl_ms)
                .invoke_async(&mut conn)
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            Ok(renewed != 0)
        })
    }

    fn claim_ttl(&self) -> Option<Duration> {
        Some(self.claim_ttl)
    }

    fn release_execution(
        &self,
        saga_id: &str,
        claim_token: &str,
    ) -> BoxFuture<'_, Result<(), SagaError>> {
        let saga_id = saga_id.to_string();
        let claim_token = claim_token.to_string();
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            let _: i32 = RELEASE_CLAIM
                .key(self.claim_key(&saga_id))
                .arg(&claim_token)
                .invoke_async(&mut conn)
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            Ok(())
        })
    }
}

/// Parses a single `MGET` chunk of saga records, logging and skipping individual corrupt JSON
/// payloads so one poisoned record cannot abort the entire recovery sweep (`RC-23`).
fn parse_incomplete_batch(ids: &[String], values: Vec<Option<String>>) -> Vec<SagaRecord> {
    let mut records = Vec::new();
    for (saga_id, raw_opt) in ids.iter().zip(values) {
        let Some(raw) = raw_opt else {
            continue;
        };
        match serde_json::from_str::<SagaRecord>(&raw) {
            Ok(record) => {
                if !record.status.is_terminal() {
                    records.push(record);
                }
            }
            Err(err) => {
                tracing::warn!(
                    saga_id = %saga_id,
                    error = %err,
                    "skipping corrupt saga record JSON in Redis during list_incomplete"
                );
            }
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::saga::coordinator::store::SagaStatus;

    #[test]
    fn namespace_controls_record_claim_and_incomplete_keys() {
        let pool = RedisPool::from_url("redis://127.0.0.1:6379").expect("pool");
        let store = RedisSagaStore::new(pool.clone());
        assert_eq!(store.record_key("s1"), "{rume:saga}:record:s1");
        assert_eq!(store.claim_key("s1"), "{rume:saga}:claim:s1");
        assert_eq!(store.incomplete_set_key(), "{rume:saga}:incomplete");

        let custom = RedisSagaStore::new(pool)
            .with_namespace(RedisNamespace::new("app:saga").expect("namespace"));
        assert_eq!(custom.record_key("s1"), "{app:saga}:record:s1");
    }

    #[test]
    fn try_with_prefix_validates_the_namespace() {
        let pool = RedisPool::from_url("redis://127.0.0.1:6379").expect("pool");
        let store = RedisSagaStore::new(pool.clone())
            .try_with_prefix("{app:saga}:")
            .expect("valid prefix");
        assert_eq!(store.record_key("s1"), "{app:saga}:record:s1");

        assert!(
            RedisSagaStore::new(pool)
                .try_with_prefix("{app:saga}:extra")
                .is_err()
        );
    }

    #[test]
    fn parse_incomplete_batch_skips_corrupt_json_and_terminal_records() {
        let valid_running = SagaRecord {
            saga_id: "s-ok".into(),
            saga_name: "order".into(),
            status: SagaStatus::Running {
                current_step: "charge".into(),
            },
            completed_steps: vec!["reserve".into()],
            compensated_steps: vec![],
            updated_at: 100,
            version: 2,
            tenant_id: None,
        };
        let valid_done = SagaRecord {
            saga_id: "s-done".into(),
            saga_name: "order".into(),
            status: SagaStatus::Success,
            completed_steps: vec!["reserve".into(), "charge".into()],
            compensated_steps: vec![],
            updated_at: 101,
            version: 3,
            tenant_id: None,
        };

        let ids = vec![
            "s-corrupt".to_string(),
            "s-missing".to_string(),
            "s-ok".to_string(),
            "s-done".to_string(),
        ];
        let values = vec![
            Some("{not-valid-json".to_string()),
            None,
            Some(serde_json::to_string(&valid_running).unwrap()),
            Some(serde_json::to_string(&valid_done).unwrap()),
        ];

        let parsed = parse_incomplete_batch(&ids, values);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].saga_id, "s-ok");
        assert_eq!(MGET_BATCH_SIZE, 500);
    }
}
