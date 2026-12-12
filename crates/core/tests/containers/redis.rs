//! Production Redis integration tests using Testcontainers.
//!
//! Validates:
//! - Real Redis connection pool lifecycle and health ping checks
//! - Key-value caching, existence, and deletion
//! - Live millisecond TTL expiration (`SET ... PX`)
//! - Set-based multi-key tag invalidation
//! - Typed [`Cache`] wrapper with cache-aside semantics

#![cfg(feature = "redis")]

use std::sync::Arc;
use std::time::Duration;

use rume::auth::{RedisSessionStore, Session, SessionStore, hash_session_id};
use rume::cache::redis::RedisCacheBackend;
use rume::cache::{Cache, CacheBackend, CacheConfig, CacheError};
use rume::coordination::{
    DistributedLock, LeaderElector, RedisDistributedLock, RedisLeaderElector,
};
use rume::jobs::{
    HeartbeatRegistry, IdempotencyStatus, IdempotencyStore, RedisHeartbeatRegistry,
    RedisIdempotencyStore,
};
use rume::resilience::{RateLimitConfig, RedisRateLimiter, ResilienceError};
use rume::tenant::{RedisTenantQuotaStore, TenantScopedCache};
use serde::{Deserialize, Serialize};

use crate::common;

/// Connects a Redis backend with a unique keyspace prefix.
async fn setup_redis_backend() -> RedisCacheBackend {
    common::containers::create_isolated_redis_backend().await
}

#[tokio::test]
async fn test_redis_pool_lifecycle_and_ping() {
    let backend = setup_redis_backend().await;

    // Verify connectivity via PING command
    backend.ping().await.expect("ping failed");
}

#[tokio::test]
async fn test_redis_cache_get_set_and_delete() {
    let backend = setup_redis_backend().await;

    // 1. Set key
    backend
        .set("session:abc123", b"authenticated-user".to_vec(), None)
        .await
        .expect("set failed");

    // 2. Verify exists
    let exists = backend
        .exists("session:abc123")
        .await
        .expect("exists failed");
    assert!(exists);

    // 3. Get key
    let value = backend.get("session:abc123").await.expect("get failed");
    assert_eq!(value.as_deref(), Some(b"authenticated-user".as_slice()));

    // 4. Delete key
    let deleted = backend
        .delete("session:abc123")
        .await
        .expect("delete failed");
    assert!(deleted);

    // 5. Verify gone
    let exists_after = backend
        .exists("session:abc123")
        .await
        .expect("exists failed");
    assert!(!exists_after);

    let value_after = backend.get("session:abc123").await.expect("get failed");
    assert_eq!(value_after, None);
}

#[tokio::test]
async fn test_redis_cache_ttl_expiration() {
    let backend = setup_redis_backend().await;

    // Set with short 150ms TTL
    backend
        .set(
            "temp:token",
            b"ephemeral-data".to_vec(),
            Some(Duration::from_millis(150)),
        )
        .await
        .expect("set failed");

    // Immediately present
    let initial = backend.get("temp:token").await.expect("get failed");
    assert_eq!(initial.as_deref(), Some(b"ephemeral-data".as_slice()));

    // Wait for Redis TTL eviction by observing the key disappear, not by
    // guessing how long the server's 150ms TTL takes to elapse.
    let backend_ref = &backend;
    let evicted = common::containers::wait_until(Duration::from_secs(2), move || async move {
        backend_ref
            .get("temp:token")
            .await
            .expect("get failed")
            .is_none()
    })
    .await;
    assert!(evicted, "value must expire after its 150ms TTL");

    // Value must be expired by the Redis server
    let expired = backend.get("temp:token").await.expect("get failed");
    assert_eq!(expired, None);
}

#[tokio::test]
async fn test_redis_cache_tag_invalidation() {
    let backend = setup_redis_backend().await;

    // Associate posts with author and category tags
    backend
        .set_with_tags(
            "article:101",
            b"rust async programming".to_vec(),
            &["author:john", "topic:rust"],
            None,
        )
        .await
        .expect("set_with_tags failed");

    backend
        .set_with_tags(
            "article:102",
            b"distributed consensus in rust".to_vec(),
            &["author:john", "topic:distributed"],
            None,
        )
        .await
        .expect("set_with_tags failed");

    backend
        .set_with_tags(
            "article:103",
            b"intro to python".to_vec(),
            &["author:jane", "topic:python"],
            None,
        )
        .await
        .expect("set_with_tags failed");

    // Invalidate all articles by author "john"
    let invalidated = backend
        .invalidate_tag("author:john")
        .await
        .expect("invalidate_tag failed");
    assert_eq!(invalidated, 2);

    // John's articles are evicted
    assert_eq!(backend.get("article:101").await.unwrap(), None);
    assert_eq!(backend.get("article:102").await.unwrap(), None);

    // Jane's article remains intact
    assert_eq!(
        backend.get("article:103").await.unwrap().as_deref(),
        Some(b"intro to python".as_slice())
    );
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UserProfile {
    id: String,
    username: String,
    tier: String,
}

#[tokio::test]
async fn test_redis_cache_typed_wrapper_cache_aside() {
    let backend = setup_redis_backend().await;
    let cache = Cache::new(backend, rume::cache::CacheConfig::default());

    let fetch_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // First call: cache miss, executes loader closure
    let fc1 = Arc::clone(&fetch_counter);
    let profile1: UserProfile = cache
        .remember(
            "user_prof:42",
            Some(Duration::from_secs(60)),
            || async move {
                fc1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(UserProfile {
                    id: "42".into(),
                    username: "alice_enterprise".into(),
                    tier: "premium".into(),
                })
            },
        )
        .await
        .expect("cache remember failed");

    assert_eq!(profile1.username, "alice_enterprise");
    assert_eq!(fetch_counter.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Second call: cache hit from live Redis, loader closure is skipped!
    let fc2 = Arc::clone(&fetch_counter);
    let profile2: UserProfile = cache
        .remember(
            "user_prof:42",
            Some(Duration::from_secs(60)),
            || async move {
                fc2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(UserProfile {
                    id: "42".into(),
                    username: "alice_enterprise".into(),
                    tier: "premium".into(),
                })
            },
        )
        .await
        .expect("cache remember failed");

    assert_eq!(profile2, profile1);
    assert_eq!(
        fetch_counter.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "loader closure must not be executed on cache hit"
    );
}

#[tokio::test]
async fn test_redis_cluster_wide_tenant_quota_coordination() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    // Two independent app server instances sharing the same distributed Redis quota store
    let shared_quota_store: Arc<dyn rume::tenant::TenantQuotaStore> =
        Arc::new(RedisTenantQuotaStore::new(pool.clone()));

    let server_a = TenantScopedCache::new(Cache::new(backend.clone(), CacheConfig::default()))
        .with_max_keys_per_tenant(3)
        .with_quota_store(Arc::clone(&shared_quota_store));

    let server_b = TenantScopedCache::new(Cache::new(backend.clone(), CacheConfig::default()))
        .with_max_keys_per_tenant(3)
        .with_quota_store(Arc::clone(&shared_quota_store));

    // Server A caches 2 keys for tenant "tenant-corp"
    server_a
        .set("tenant-corp", "doc:1", &"data 1", None)
        .await
        .expect("server A set doc:1 failed");
    server_a
        .set("tenant-corp", "doc:2", &"data 2", None)
        .await
        .expect("server A set doc:2 failed");

    assert_eq!(server_a.active_key_count("tenant-corp").await.unwrap(), 2);

    // Server B caches 1 key for tenant "tenant-corp" (now total 3, hitting quota limit of 3)
    server_b
        .set("tenant-corp", "doc:3", &"data 3", None)
        .await
        .expect("server B set doc:3 failed");

    assert_eq!(server_b.active_key_count("tenant-corp").await.unwrap(), 3);

    // Now Server A attempts to cache a 4th key -> REJECTED cluster-wide by Redis quota store!
    let attempt_overflow = server_a
        .set("tenant-corp", "doc:4", &"overflow", None)
        .await;
    match attempt_overflow {
        Err(CacheError::QuotaExceeded(msg)) => {
            assert!(msg.contains("tenant 'tenant-corp' exceeded quota of 3 keys"));
        }
        other => panic!("expected QuotaExceeded error, got: {other:?}"),
    }

    // Server B deletes one key
    server_b
        .delete("tenant-corp", "doc:3")
        .await
        .expect("delete failed");
    assert_eq!(server_a.active_key_count("tenant-corp").await.unwrap(), 2);

    // Server A can now store doc:4
    server_a
        .set("tenant-corp", "doc:4", &"data 4", None)
        .await
        .expect("server A should now store doc:4");

    // Invalidate full tenant -> resets quota count to 0 in Redis
    server_b
        .invalidate_tenant("tenant-corp")
        .await
        .expect("invalidate_tenant failed");
    assert_eq!(server_a.active_key_count("tenant-corp").await.unwrap(), 0);
}

#[tokio::test]
async fn test_redis_sliding_window_rate_limiter() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    let config = RateLimitConfig {
        max_requests: 3,
        window: Duration::from_millis(500),
        ..Default::default()
    };

    let limiter = RedisRateLimiter::new(pool, config);
    // Why: the Redis instance is shared by the parallel container tests; a fixed
    // client key lets another suite's requests consume this window.
    let client = format!("client-{}", uuid::Uuid::new_v4());

    // 1st request -> remaining = 2
    let s1 = limiter.check(&client).await.expect("check 1");
    assert_eq!(s1.remaining, 2);

    // 2nd request -> remaining = 1
    let s2 = limiter.check(&client).await.expect("check 2");
    assert_eq!(s2.remaining, 1);

    // 3rd request -> remaining = 0
    let s3 = limiter.check(&client).await.expect("check 3");
    assert_eq!(s3.remaining, 0);

    // 4th request -> RateLimited
    let err = limiter.check(&client).await;
    match err {
        Err(ResilienceError::RateLimited { retry_after_secs }) => {
            assert!(retry_after_secs >= 1);
        }
        other => panic!("expected RateLimited error, got: {other:?}"),
    }

    // A different client is NOT affected
    let other_client = limiter
        .check("client-10.0.0.2")
        .await
        .expect("other client");
    assert_eq!(other_client.remaining, 2);

    // Wait for the sliding window to elapse by probing until the limiter
    // admits the client again. Rejected probes do not consume a slot (the Lua
    // script only records timestamps for admitted requests), so the first
    // admitted probe is equivalent to the single post-sleep check.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let s_after = loop {
        match limiter.check(&client).await {
            Ok(status) => break status,
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => panic!("sliding window did not elapse: {err:?}"),
        }
    };

    // First client can make requests again!
    assert_eq!(s_after.remaining, 2);
}

#[tokio::test]
async fn test_redis_distributed_lock_mutual_exclusion_and_fencing() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    let node_a = RedisDistributedLock::new(pool.clone());
    let node_b = RedisDistributedLock::new(pool.clone());
    // Why unique: one shared Redis server, and fencing tokens must start at 1.
    let resource = format!("report-generator-{}", uuid::Uuid::new_v4().simple());

    // 1. Node A acquires lock
    let mut guard_a = node_a
        .acquire(&resource, Duration::from_secs(5))
        .await
        .expect("acquire node_a")
        .expect("should acquire guard");

    assert_eq!(guard_a.resource, resource);
    assert_eq!(guard_a.fencing_token, 1);

    // 2. Node B attempts acquisition on same resource -> returns None
    let guard_b = node_b
        .acquire(&resource, Duration::from_secs(5))
        .await
        .expect("acquire node_b");
    assert!(guard_b.is_none());

    // 3. Node A renews active lock
    node_a
        .renew(&mut guard_a, Duration::from_secs(5))
        .await
        .expect("renewal should succeed");

    // 4. Node A releases lock
    let released = node_a.release(guard_a).await.expect("release");
    assert!(released);

    // 5. Node B can now acquire, receiving monotonically increased fencing token
    let guard_b_new = node_b
        .acquire(&resource, Duration::from_secs(5))
        .await
        .expect("acquire node_b after release")
        .expect("guard present");

    assert_eq!(guard_b_new.fencing_token, 2);
    node_b.release(guard_b_new).await.expect("release b");
}

#[tokio::test]
async fn test_redis_leader_election_failover_and_terms() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    let elector_a = RedisLeaderElector::new(pool.clone());
    let elector_b = RedisLeaderElector::new(pool.clone());
    // Why unique: one shared Redis server, and terms must start at 1.
    let role = format!("scheduler-{}", uuid::Uuid::new_v4().simple());

    // 1. Elector A acquires leadership
    let lease_a = elector_a
        .try_acquire(&role, "worker-1", Duration::from_secs(5))
        .await
        .expect("acquire a")
        .expect("lease present");

    assert_eq!(lease_a.role, role);
    assert_eq!(lease_a.candidate_id, "worker-1");
    assert_eq!(lease_a.term, 1);

    // 2. Elector B fails to acquire active leadership
    let lease_b = elector_b
        .try_acquire(&role, "worker-2", Duration::from_secs(5))
        .await
        .expect("acquire b");
    assert!(lease_b.is_none());

    // 3. Query active leader returns Elector A
    let leader = elector_b
        .get_leader(&role)
        .await
        .expect("get leader")
        .expect("leader present");
    assert_eq!(leader.candidate_id, "worker-1");
    assert_eq!(leader.term, 1);

    // 4. Elector A renews
    let renewed = elector_a
        .renew(&role, "worker-1", leader.term, Duration::from_secs(5))
        .await
        .expect("renew")
        .expect("renewed lease");
    assert_eq!(renewed.term, 1);

    // 5. Elector A resigns
    let resigned = elector_a
        .resign(&role, "worker-1", leader.term)
        .await
        .expect("resign");
    assert!(resigned);

    // 6. Elector B acquires with next term
    let lease_b_new = elector_b
        .try_acquire(&role, "worker-2", Duration::from_secs(5))
        .await
        .expect("acquire b new")
        .expect("lease b present");

    assert_eq!(lease_b_new.candidate_id, "worker-2");
    assert_eq!(lease_b_new.term, 2);

    // 6b. A delayed renew/resign from worker-1's old term must be rejected.
    assert!(
        elector_a
            .renew("scheduler", "worker-1", 1, Duration::from_secs(5))
            .await
            .expect("stale renew")
            .is_none()
    );
    assert!(
        !elector_a
            .resign("scheduler", "worker-1", 1)
            .await
            .expect("stale resign")
    );

    // 7. Leadership auto-fails over on crash (TTL expiry), not just on resign
    let expiring_role = format!("expiring-role-{}", uuid::Uuid::new_v4().simple());
    let expiring = elector_a
        .try_acquire(&expiring_role, "worker-a", Duration::from_secs(5))
        .await
        .expect("acquire expiring")
        .expect("expiring lease");
    assert_eq!(expiring.term, 1);

    // Simulate the crash by expiring the leader key instead of waiting out a
    // short wall-clock lease.
    let leader_key = rume::redis::RedisNamespace::new("rume:leader")
        .expect("default leader namespace")
        .key(
            rume::redis::HashTagMode::EntityScoped,
            &expiring_role,
            "leader",
        );
    let mut conn = pool.get().await.expect("redis connection");
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(&leader_key)
        .arg(1)
        .query_async(&mut *conn)
        .await
        .expect("expire leader key");

    let mut successor = None;
    for _ in 0..100 {
        if let Ok(Some(lease)) = elector_b
            .try_acquire(&expiring_role, "worker-b", Duration::from_secs(5))
            .await
        {
            successor = Some(lease);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let successor = successor.expect("a new leader must take over after TTL expiry");
    assert_eq!(successor.candidate_id, "worker-b");
    assert_eq!(successor.term, 2);
}

#[tokio::test]
async fn test_redis_heartbeat_registry_and_dead_worker_reaping() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    let registry = RedisHeartbeatRegistry::new(pool).with_namespace(
        rume::redis::RedisNamespace::new(format!("test:heartbeats:{}", uuid::Uuid::new_v4()))
            .expect("valid heartbeat namespace"),
    );

    // Record worker-1 with short TTL (100ms) and worker-2 with long TTL (10s)
    registry
        .record_heartbeat("worker-1", Duration::from_millis(100))
        .await
        .expect("record 1");
    registry
        .record_heartbeat("worker-2", Duration::from_secs(10))
        .await
        .expect("record 2");

    assert!(registry.is_alive("worker-1").await.expect("is alive 1"));
    assert!(registry.is_alive("worker-2").await.expect("is alive 2"));

    // Wait for worker-1's 100ms heartbeat TTL to expire by polling liveness.
    let registry_ref = &registry;
    let expired = common::containers::wait_until(Duration::from_secs(2), move || async move {
        !registry_ref.is_alive("worker-1").await.expect("is alive 1")
    })
    .await;
    assert!(expired, "worker-1 heartbeat must expire");

    assert!(!registry.is_alive("worker-1").await.expect("is alive 1"));
    assert!(registry.is_alive("worker-2").await.expect("is alive 2"));

    // Reap dead workers
    let reaped = registry.reap_dead_workers().await.expect("reap");
    assert_eq!(reaped, vec!["worker-1"]);

    // Verify worker-2 remains active
    assert!(registry.is_alive("worker-2").await.expect("is alive 2"));
}

#[tokio::test]
async fn test_redis_idempotency_store() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    let store = RedisIdempotencyStore::new(pool).with_namespace(
        rume::redis::RedisNamespace::new(format!("test:idemp:{}", uuid::Uuid::new_v4().simple()))
            .expect("valid namespace"),
    );

    // 1. Initial attempt -> New
    let s1 = store
        .try_acquire("tx-uuid-999", Duration::from_secs(10))
        .await
        .expect("acquire");
    assert_eq!(s1, IdempotencyStatus::New);

    // 2. Concurrent attempt while in progress -> InProgress
    let s2 = store
        .try_acquire("tx-uuid-999", Duration::from_secs(10))
        .await
        .expect("acquire 2");
    assert_eq!(s2, IdempotencyStatus::InProgress);

    // 3. Mark completed with payload
    store
        .complete("tx-uuid-999", Some(b"order-id:456".to_vec()))
        .await
        .expect("complete");

    // 4. Subsequent attempt -> Completed with cached payload
    let s3 = store
        .try_acquire("tx-uuid-999", Duration::from_secs(10))
        .await
        .expect("acquire 3");
    assert_eq!(
        s3,
        IdempotencyStatus::Completed(Some(b"order-id:456".to_vec()))
    );

    // 5. Release key -> allows new execution
    store.release("tx-uuid-999").await.expect("release");
    let s4 = store
        .try_acquire("tx-uuid-999", Duration::from_secs(10))
        .await
        .expect("acquire 4");
    assert_eq!(s4, IdempotencyStatus::New);
}

#[tokio::test]
async fn test_redis_idempotency_store_token_fencing_and_heartbeat_renewal() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();
    let store = RedisIdempotencyStore::new(pool).with_namespace(
        rume::redis::RedisNamespace::new(format!("test:idemp:{}", uuid::Uuid::new_v4().simple()))
            .expect("valid namespace"),
    );
    let key = "fencing-test-key-42";

    // 1. Worker A acquires key with token-A
    let status_a = store
        .try_acquire_with_token(key, "token-A", Duration::from_secs(60))
        .await
        .expect("acquire token-A");
    assert_eq!(status_a, IdempotencyStatus::New);

    // 2. Worker B attempts to complete or release with token-B -> fails closed with IdempotencyLockLost
    let comp_err = store
        .complete_with_token(key, "token-B", Some(b"fake-completion".to_vec()))
        .await;
    assert!(
        matches!(comp_err, Err(rume::jobs::JobError::IdempotencyLockLost(_))),
        "complete with wrong token must fail closed with IdempotencyLockLost, got: {comp_err:?}"
    );

    let rel_err = store.release_with_token(key, "token-B").await;
    assert!(
        matches!(rel_err, Err(rume::jobs::JobError::IdempotencyLockLost(_))),
        "release with wrong token must fail closed with IdempotencyLockLost, got: {rel_err:?}"
    );

    // 3. Worker B attempts to extend lock with token-B -> fails closed with IdempotencyLockLost
    let ext_err = store
        .extend_lock_with_token(key, "token-B", Duration::from_secs(120))
        .await;
    assert!(
        matches!(ext_err, Err(rume::jobs::JobError::IdempotencyLockLost(_))),
        "extend with wrong token must fail closed with IdempotencyLockLost, got: {ext_err:?}"
    );

    // 4. Worker A extends its own lock -> succeeds
    store
        .extend_lock_with_token(key, "token-A", Duration::from_secs(120))
        .await
        .expect("extend lock with correct token-A must succeed");

    // 5. Worker A completes the key -> succeeds
    store
        .complete_with_token(key, "token-A", Some(b"actual-result".to_vec()))
        .await
        .expect("complete with correct token-A must succeed");

    // 6. Verification: subsequent acquire sees Completed
    let status_after = store
        .try_acquire_with_token(key, "token-C", Duration::from_secs(60))
        .await
        .expect("subsequent acquire");
    assert_eq!(
        status_after,
        IdempotencyStatus::Completed(Some(b"actual-result".to_vec()))
    );

    // 7. Extending a completed key -> fails, the lock no longer exists
    let ext_completed = store
        .extend_lock_with_token(key, "token-A", Duration::from_secs(60))
        .await;
    assert!(
        ext_completed.is_err(),
        "extending a completed idempotency key must fail, got: {ext_completed:?}"
    );
}

#[tokio::test]
async fn test_redis_session_store_save_load_ttl_and_destroy() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    let server_1 = RedisSessionStore::new(pool.clone());
    let server_2 = RedisSessionStore::new(pool.clone());

    let mut session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "session_xyz",
        "user_admin",
        10,
    )
    .with_role("admin")
    .with_permission("users:write");
    session
        .data
        .insert("ip".to_string(), "192.168.1.1".to_string());

    // 1. Server 1 saves session
    server_1.save(session.clone()).await.expect("save session");

    // 2. Server 2 loads session (multi-instance session sharing)
    let loaded = server_2
        .load("session_xyz")
        .await
        .expect("load session")
        .expect("session present");

    assert_eq!(loaded.id, "session_xyz");
    assert_eq!(loaded.user_id, "user_admin");
    assert_eq!(loaded.roles, vec!["admin"]);
    assert_eq!(loaded.permissions, vec!["users:write"]);
    assert_eq!(loaded.data.get("ip").unwrap(), "192.168.1.1");

    // 3. Server 2 destroys session
    server_2
        .destroy("session_xyz")
        .await
        .expect("destroy session");
    assert!(server_1.load("session_xyz").await.unwrap().is_none());

    // 4. Session TTL expiration (deterministic — no wall-clock sleep):
    // Verify `save` applies a positive Redis TTL, then force immediate key expiration
    // via `PEXPIREAT ... 1` before confirming `load` returns `None`.
    let short_session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "session_temp",
        "user_guest",
        60,
    );
    server_1.save(short_session).await.expect("save temp");
    assert!(server_2.load("session_temp").await.unwrap().is_some());

    {
        let mut conn = pool.get().await.expect("redis conn");
        let key = format!("{{rume:session}}:{}", hash_session_id("session_temp"));
        assert!(!key.contains("session_temp"), "raw ID must never be a key");
        let stored: Vec<u8> = deadpool_redis::redis::cmd("GET")
            .arg(&key)
            .query_async(&mut *conn)
            .await
            .expect("GET");
        assert!(
            !String::from_utf8_lossy(&stored).contains("session_temp"),
            "raw ID must never be stored in the session value"
        );
        let pttl: i64 = deadpool_redis::redis::cmd("PTTL")
            .arg(&key)
            .query_async(&mut *conn)
            .await
            .expect("PTTL");
        assert!(
            pttl > 0 && pttl <= 60_000,
            "expected positive session TTL <= 60_000ms, got {pttl}"
        );
        let expired: i64 = deadpool_redis::redis::cmd("PEXPIREAT")
            .arg(&key)
            .arg(1_i64)
            .query_async(&mut *conn)
            .await
            .expect("PEXPIREAT");
        assert_eq!(expired, 1, "expected session key to be expired immediately");
    }
    assert!(server_2.load("session_temp").await.unwrap().is_none());

    // 5. Session ID regeneration (rotation):
    //    (a) all-empty collections & None tenant_id (Lua cjson empty table handling)
    let empty_session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "session_empty_old",
        "user_empty",
        300,
    );
    server_1
        .save(empty_session)
        .await
        .expect("save empty session before regen");
    let rotated_empty = server_1
        .regenerate_id("session_empty_old")
        .await
        .expect("regenerate empty session id");
    assert_ne!(rotated_empty.id, "session_empty_old");
    assert_eq!(rotated_empty.user_id, "user_empty");
    assert_eq!(rotated_empty.tenant_id, None);
    assert!(rotated_empty.roles.is_empty());
    assert!(rotated_empty.permissions.is_empty());
    assert!(rotated_empty.data.is_empty());
    assert!(server_2.load("session_empty_old").await.unwrap().is_none());
    let loaded_empty = server_2
        .load(&rotated_empty.id)
        .await
        .unwrap()
        .expect("rotated empty session active");
    assert_eq!(loaded_empty, rotated_empty);

    //    (b) fully populated Session (tenant_id, roles, permissions, data)
    let reg_session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "session_old",
        "user_rot",
        300,
    )
    .with_tenant_id("tenant-acme")
    .with_role("editor")
    .with_role("reviewer")
    .with_permission("posts:publish")
    .with_data("ip", "10.0.0.42")
    .with_data("ua", "rume-container-test");
    server_1.save(reg_session).await.expect("save before regen");
    let rotated = server_1
        .regenerate_id("session_old")
        .await
        .expect("regenerate id");
    assert_ne!(rotated.id, "session_old");
    assert_eq!(rotated.user_id, "user_rot");
    assert_eq!(rotated.tenant_id.as_deref(), Some("tenant-acme"));
    assert_eq!(rotated.roles, vec!["editor", "reviewer"]);
    assert_eq!(rotated.permissions, vec!["posts:publish"]);
    assert_eq!(
        rotated.data.get("ip").map(String::as_str),
        Some("10.0.0.42")
    );
    assert_eq!(
        rotated.data.get("ua").map(String::as_str),
        Some("rume-container-test")
    );
    assert!(
        server_2.load("session_old").await.unwrap().is_none(),
        "old session key destroyed"
    );
    let loaded_full = server_2
        .load(&rotated.id)
        .await
        .unwrap()
        .expect("new session key active");
    assert_eq!(loaded_full, rotated);

    // 6. Regeneration error paths: non-existent, expired, and corrupt/non-object JSON
    let non_existent_err = server_1
        .regenerate_id("session_does_not_exist")
        .await
        .unwrap_err();
    assert!(matches!(
        non_existent_err,
        rume::auth::AuthError::InvalidCredentials(_)
    ));

    let expired_session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "session_to_expire",
        "user_exp",
        1,
    );
    server_1.save(expired_session).await.expect("save expired");
    // Poll the read path until the 1-second session TTL has elapsed.
    let server_ref = &server_1;
    let expired = common::containers::wait_until(Duration::from_secs(3), move || async move {
        server_ref
            .load("session_to_expire")
            .await
            .unwrap()
            .is_none()
    })
    .await;
    assert!(
        expired,
        "session must expire before regeneration is attempted"
    );
    let expired_err = server_1
        .regenerate_id("session_to_expire")
        .await
        .unwrap_err();
    assert!(matches!(
        expired_err,
        rume::auth::AuthError::InvalidCredentials(_)
    ));

    let mut conn = pool.get().await.expect("redis conn for corrupt test");
    for (bad_id, bad_payload) in [
        ("session_corrupt_json", "{not-valid-json"),
        ("session_corrupt_array", "[1,2,3]"),
        (
            "session_corrupt_exp",
            r#"{"id":"session_corrupt_exp","user_id":"u1","expires_at":"not-a-number"}"#,
        ),
    ] {
        let _: () = redis::cmd("SET")
            .arg(format!("{{rume:session}}:{}", hash_session_id(bad_id)))
            .arg(bad_payload)
            .arg("EX")
            .arg(60)
            .query_async(&mut *conn)
            .await
            .expect("seed corrupt payload");
        let corrupt_err = server_1.regenerate_id(bad_id).await.unwrap_err();
        assert!(
            matches!(corrupt_err, rume::auth::AuthError::ProviderError(_)),
            "corrupt payload '{bad_payload}' must fail with ProviderError, got {corrupt_err:?}"
        );
    }
}

#[tokio::test]
async fn test_redis_cache_clear_does_not_wipe_sessions() {
    let backend = setup_redis_backend().await;
    let pool = backend.pool().clone();

    // Session store on the same Redis logical database
    let session_store = RedisSessionStore::new(pool.clone());
    let session = Session::new(
        rume::now().timestamp().max(0) as u64,
        "session_survive_clear",
        "user_persist",
        3600,
    );
    session_store.save(session).await.expect("save session");

    // Cache operations on the same Redis
    backend
        .set("cached_key_1", b"val_1".to_vec(), None)
        .await
        .expect("set cache 1");
    backend
        .set("cached_key_2", b"val_2".to_vec(), None)
        .await
        .expect("set cache 2");

    // Clear the cache
    backend.clear().await.expect("clear cache");

    // Cache keys are gone
    assert!(backend.get("cached_key_1").await.unwrap().is_none());
    assert!(backend.get("cached_key_2").await.unwrap().is_none());

    // Session key is STILL PRESENT and completely intact
    let loaded_session = session_store
        .load("session_survive_clear")
        .await
        .expect("load session");
    assert!(
        loaded_session.is_some(),
        "cache clear must not wipe sessions from logical database"
    );
    assert_eq!(loaded_session.unwrap().user_id, "user_persist");
}

#[tokio::test]
async fn test_redis_cache_tag_invalidation_does_not_shrink_longer_ttl() {
    let backend = setup_redis_backend().await;

    // Write A with 1-hour TTL
    backend
        .set_with_tags(
            "key_a",
            b"data_a".to_vec(),
            &["shared_tag"],
            Some(Duration::from_secs(3600)),
        )
        .await
        .expect("set key A");

    // Write B with 1-second TTL (same tag)
    backend
        .set_with_tags(
            "key_b",
            b"data_b".to_vec(),
            &["shared_tag"],
            Some(Duration::from_secs(1)),
        )
        .await
        .expect("set key B");

    // Write N with no TTL (permanent, same tag)
    backend
        .set_with_tags("key_n", b"data_n".to_vec(), &["shared_tag"], None)
        .await
        .expect("set key N");

    // Wait for B's 1-second TTL to elapse by observing the key disappear; the
    // tag set must NOT shrink below A's or N's lifetime.
    let backend_ref = &backend;
    let expired = common::containers::wait_until(Duration::from_secs(3), move || async move {
        backend_ref.get("key_b").await.unwrap().is_none()
    })
    .await;
    assert!(expired, "key_b must expire after its 1-second TTL");

    // B has expired
    assert!(backend.get("key_b").await.unwrap().is_none());

    // A and N are still alive
    assert!(backend.get("key_a").await.unwrap().is_some());
    assert!(backend.get("key_n").await.unwrap().is_some());

    // Invalidate tag "shared_tag"
    let deleted_count = backend
        .invalidate_tag("shared_tag")
        .await
        .expect("invalidate shared_tag");
    assert_eq!(deleted_count, 2, "must delete live members A and N");

    // Both A and N must now be gone
    assert!(
        backend.get("key_a").await.unwrap().is_none(),
        "key A must be invalidated"
    );
    assert!(
        backend.get("key_n").await.unwrap().is_none(),
        "key N must be invalidated"
    );
}

#[tokio::test]
async fn test_redis_tag_invalidation_preserves_overwritten_values() {
    let backend = setup_redis_backend().await;

    backend
        .set_with_tags("key", b"old".to_vec(), &["old_tag"], None)
        .await
        .expect("set old value");
    // Overwrite with a new generation and new tags: the old tag entry is stale.
    backend
        .set_with_tags("key", b"new".to_vec(), &["new_tag"], None)
        .await
        .expect("overwrite value");

    assert_eq!(
        backend
            .invalidate_tag("old_tag")
            .await
            .expect("invalidate old tag"),
        0,
        "the stale tag must not evict the overwritten value"
    );
    assert_eq!(backend.get("key").await.unwrap(), Some(b"new".to_vec()));
    assert_eq!(
        backend
            .invalidate_tag("new_tag")
            .await
            .expect("invalidate new tag"),
        1
    );
    assert!(backend.get("key").await.unwrap().is_none());
}

#[cfg(feature = "saml")]
#[tokio::test]
async fn container_redis_saml_replay_cache_blocks_replay_and_sets_ttl() {
    use rume::enterprise::{AsyncSamlReplayCache, RedisSamlReplayCache};
    let pool = common::containers::create_isolated_redis_pool().await;
    let cache = RedisSamlReplayCache::new(rume::redis::RedisPool::new(pool.clone()))
        .with_max_clock_skew_secs(30);

    let now = 1_700_000_000_u64;
    let assertion_id = format!("_saml_replay_{}", uuid::Uuid::new_v4().simple());

    // First sighting succeeds.
    let first = cache
        .record_if_absent_async(&assertion_id, now + 600, now)
        .await
        .expect("first record_if_absent_async");
    assert!(first, "first assertion sighting must return Ok(true)");

    // Replay is rejected.
    let replay = cache
        .record_if_absent_async(&assertion_id, now + 600, now + 1)
        .await
        .expect("replay record_if_absent_async");
    assert!(!replay, "replayed assertion must return Ok(false)");

    // TTL is set on the Redis key.
    let key = cache.format_key(&assertion_id);
    let mut conn = pool.get().await.expect("get redis connection");
    let ttl: i64 = deadpool_redis::redis::cmd("TTL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .expect("query TTL");
    assert!(ttl > 0, "expected positive TTL on {key}, got {ttl}");
}

#[tokio::test]
async fn container_redis_presence_round_trip_expiry_and_tenant_isolation() {
    use rume_foundation::time::{TestClock, scope};
    use rume_realtime::broadcast::{Member, PresenceError, PresenceStore, RedisPresenceStore};
    use serde_json::json;
    let pool = common::containers::create_isolated_redis_pool().await;
    let store = RedisPresenceStore::new(rume::redis::RedisPool::new(pool))
        .try_with_prefix(format!(
            "rume:test:presence:{}:",
            uuid::Uuid::new_v4().simple()
        ))
        .expect("valid presence prefix")
        .with_default_ttl(Duration::from_secs(600));

    // Why: scope a frozen TestClock (starting at wall-clock now so the Redis key
    // TTL stays in the future) and advance it instead of sleeping for expiry.
    let clock = Arc::new(TestClock::frozen_at(rume_foundation::time::now()));
    scope(clock.clone(), async {
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-2", json!({ "name": "B" })),
            )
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
        store
            .join(
                "other",
                "presence-teams.7",
                Member::new("user-3", json!({ "name": "C" })),
            )
            .await
            .expect("join other tenant");

        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("acme members"),
            vec![
                Member::new("user-1", json!({ "name": "A" })),
                Member::new("user-2", json!({ "name": "B" })),
            ],
            "members are ordered by id and scoped to the tenant"
        );
        assert_eq!(
            store
                .members("other", "presence-teams.7")
                .await
                .expect("other tenant members"),
            vec![Member::new("user-3", json!({ "name": "C" }))],
            "another tenant must never see acme's members"
        );

        store
            .heartbeat(
                "acme",
                "presence-teams.7",
                "user-1",
                Duration::from_secs(1200),
            )
            .await
            .expect("heartbeat user-1");
        assert_eq!(
            store
                .heartbeat(
                    "acme",
                    "presence-teams.7",
                    "missing",
                    Duration::from_secs(1200),
                )
                .await,
            Err(PresenceError::NotJoined)
        );

        store
            .leave("acme", "presence-teams.7", "user-2")
            .await
            .expect("leave user-2");
        store
            .leave("acme", "presence-teams.7", "user-2")
            .await
            .expect("idempotent leave");
        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members after leave"),
            vec![Member::new("user-1", json!({ "name": "A" }))]
        );

        clock.advance(Duration::from_secs(1201));
        assert!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("expired members")
                .is_empty(),
            "members expire once the clock passes their TTL"
        );
    })
    .await;
}

#[tokio::test]
async fn container_redis_presence_rejoin_replaces_the_superseded_payload() {
    use rume_realtime::broadcast::{Member, PresenceStore, RedisPresenceStore};
    use serde_json::json;
    let pool = common::containers::create_isolated_redis_pool().await;
    let prefix = format!("rume:test:presence:{}:", uuid::Uuid::new_v4().simple());
    let store = RedisPresenceStore::new(rume::redis::RedisPool::new(pool.clone()))
        .try_with_prefix(prefix.clone())
        .expect("valid presence prefix")
        .with_default_ttl(Duration::from_secs(600));

    store
        .join(
            "acme",
            "presence-teams.7",
            Member::new("user-1", json!({ "name": "A" })),
        )
        .await
        .expect("join");
    store
        .join(
            "acme",
            "presence-teams.7",
            Member::new("user-1", json!({ "name": "A2" })),
        )
        .await
        .expect("re-join");

    let mut conn = pool.get().await.expect("redis connection");
    let keys: Vec<String> = deadpool_redis::redis::cmd("KEYS")
        .arg(format!("{prefix}*"))
        .query_async(&mut conn)
        .await
        .expect("keys");
    assert_eq!(keys.len(), 1, "one presence key expected");
    let card: i64 = deadpool_redis::redis::cmd("ZCARD")
        .arg(&keys[0])
        .query_async(&mut conn)
        .await
        .expect("zcard");
    assert_eq!(
        card, 1,
        "a re-join must replace the superseded payload instead of leaving it for TTL"
    );
}

#[tokio::test]
async fn test_redis_cache_matches_in_memory_model_under_randomized_operations() {
    let redis = setup_redis_backend().await;
    let memory = rume::cache::InMemoryCacheBackend::new();
    let keys = ["a", "b", "c", "d", "e"];
    let tags = ["x", "y"];

    // Deterministic LCG: the same sequence runs on every machine.
    let mut seed = 0x5eed_u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed
    };

    for step in 0..200 {
        let key = keys[(next() % keys.len() as u64) as usize];
        let value = format!("v{}", next() % 97).into_bytes();
        let tag = tags[(next() % tags.len() as u64) as usize];
        match next() % 8 {
            0 => {
                redis.set(key, value.clone(), None).await.unwrap();
                memory.set(key, value, None).await.unwrap();
            }
            1 => {
                redis
                    .set_with_tags(key, value.clone(), &[tag], None)
                    .await
                    .unwrap();
                memory
                    .set_with_tags(key, value, &[tag], None)
                    .await
                    .unwrap();
            }
            2 => assert_eq!(
                redis.get(key).await.unwrap(),
                memory.get(key).await.unwrap()
            ),
            3 => assert_eq!(
                redis.exists(key).await.unwrap(),
                memory.exists(key).await.unwrap()
            ),
            4 => assert_eq!(
                redis.delete(key).await.unwrap(),
                memory.delete(key).await.unwrap()
            ),
            5 => {
                let mut a = redis.invalidate_tag_keys(tag).await.unwrap();
                let mut b = memory.invalidate_tag_keys(tag).await.unwrap();
                a.sort();
                b.sort();
                assert_eq!(a, b, "tag invalidation diverged at step {step}");
            }
            6 => {
                redis.clear_prefix(key).await.unwrap();
                memory.clear_prefix(key).await.unwrap();
            }
            7 => {
                assert_eq!(
                    redis.invalidate_tag(tag).await.unwrap(),
                    memory.invalidate_tag(tag).await.unwrap()
                );
            }
            _ => {
                // A zero TTL expires immediately in both backends, so the
                // per-step comparison below never races a real clock.
                redis
                    .set(key, value.clone(), Some(Duration::ZERO))
                    .await
                    .unwrap();
                memory.set(key, value, Some(Duration::ZERO)).await.unwrap();
            }
        }

        for k in keys {
            assert_eq!(
                redis.get(k).await.unwrap(),
                memory.get(k).await.unwrap(),
                "backends diverged for key {k:?} at step {step}"
            );
        }
    }

    // Real TTL expiry transition: poll until both backends have dropped the
    // key, then confirm it never becomes visible again.
    let ttl_key = "ttl-transition";
    let ttl = Duration::from_millis(250);
    redis
        .set(ttl_key, b"expiring".to_vec(), Some(ttl))
        .await
        .unwrap();
    memory
        .set(ttl_key, b"expiring".to_vec(), Some(ttl))
        .await
        .unwrap();
    let expired = common::containers::wait_until(Duration::from_secs(5), || async {
        redis.get(ttl_key).await.unwrap().is_none() && memory.get(ttl_key).await.unwrap().is_none()
    })
    .await;
    assert!(expired, "both backends must expire the key");
    assert_eq!(redis.get(ttl_key).await.unwrap(), None);
    assert_eq!(memory.get(ttl_key).await.unwrap(), None);
}
