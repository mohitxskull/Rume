//! Live 3-node Redis Cluster conformance for every multi-key Lua script.
//!
//! Each subsystem's keys share one `{...}` hash tag, so aiming a namespace at
//! the node that owns its slot must execute every script without `CROSSSLOT`
//! (or `MOVED`) errors.

#![cfg(feature = "redis")]

use std::time::Duration;

use rume::auth::{RedisSessionStore, Session, SessionStore};
use rume::cache::CacheBackend;
use rume::cache::redis::RedisCacheBackend;
use rume::coordination::{
    DistributedLock, LeaderElector, RedisDistributedLock, RedisLeaderElector,
};
use rume::jobs::{IdempotencyStatus, IdempotencyStore, RedisIdempotencyStore};
use rume::redis::RedisPool;
use rume::tenant::{RedisTenantQuotaStore, TenantQuotaStore};

use crate::common::containers;

fn unique_prefix(subsystem: &str) -> String {
    format!("rume:test:{subsystem}:{}", uuid::Uuid::new_v4().simple())
}

/// A pool connected to the cluster node that owns `prefix`'s hash slot.
async fn pool_for(prefix: &str) -> RedisPool {
    let url = containers::redis_cluster_url_for_key(prefix).await;
    RedisPool::from_url(&url).expect("create redis pool")
}

#[tokio::test]
async fn redis_cluster_has_three_masters_covering_every_slot() {
    let urls = containers::redis_cluster_urls();
    assert_eq!(urls.len(), 3, "expected a 3-node cluster: {urls:?}");

    let client = redis::Client::open(urls[0].clone()).expect("cluster URL");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect to cluster node");
    let info: String = redis::cmd("CLUSTER")
        .arg("INFO")
        .query_async(&mut conn)
        .await
        .expect("CLUSTER INFO");
    assert!(info.contains("cluster_state:ok"), "{info}");
    assert!(info.contains("cluster_known_nodes:3"), "{info}");
    assert!(info.contains("cluster_size:3"), "{info}");

    let slots: redis::Value = redis::cmd("CLUSTER")
        .arg("SLOTS")
        .query_async(&mut conn)
        .await
        .expect("CLUSTER SLOTS");
    let redis::Value::Array(ranges) = slots else {
        panic!("unexpected CLUSTER SLOTS reply");
    };
    let mut covered = vec![false; 16384];
    for range in ranges {
        let redis::Value::Array(parts) = range else {
            continue;
        };
        let (Some(redis::Value::Int(start)), Some(redis::Value::Int(end))) =
            (parts.first(), parts.get(1))
        else {
            continue;
        };
        for slot in *start..=*end {
            covered[usize::try_from(slot).expect("slot")] = true;
        }
    }
    assert!(
        covered.iter().all(|covered| *covered),
        "every Redis Cluster slot must be assigned"
    );
}

#[tokio::test]
async fn cache_multi_key_scripts_are_cluster_safe() {
    let prefix = unique_prefix("cache");
    let url = containers::redis_cluster_url_for_key(&prefix).await;
    let backend = RedisCacheBackend::new(&url)
        .expect("cache backend")
        .try_with_prefix(prefix)
        .expect("cache prefix");

    backend
        .set_with_tags(
            "tagged",
            b"value".to_vec(),
            &["tag-a", "tag-b"],
            Some(Duration::from_secs(30)),
        )
        .await
        .expect("set_with_tags");
    assert_eq!(
        backend.get("tagged").await.expect("get").as_deref(),
        Some(b"value".as_slice())
    );
    assert_eq!(
        backend.invalidate_tag("tag-a").await.expect("invalidate"),
        1
    );
    assert!(backend.get("tagged").await.expect("get after").is_none());

    backend
        .set_with_tags("detached", b"v".to_vec(), &["tag-c"], None)
        .await
        .expect("set tagged for delete");
    backend
        .delete("detached")
        .await
        .expect("detach tag on delete");
}

#[tokio::test]
async fn idempotency_multi_key_scripts_are_cluster_safe() {
    let prefix = unique_prefix("idempotency");
    // Why route by the operation key: the idempotency keys are
    // `{prefix}:{key}`, so the operation is the Cluster hash tag.
    let url = containers::redis_cluster_url_for_key("operation").await;
    let store = RedisIdempotencyStore::new(RedisPool::from_url(&url).expect("redis pool"))
        .try_with_prefix(prefix)
        .expect("idempotency prefix");

    assert_eq!(
        store
            .try_acquire_with_token("operation", "token-1", Duration::from_secs(30))
            .await
            .expect("acquire"),
        IdempotencyStatus::New
    );
    store
        .extend_lock_with_token("operation", "token-1", Duration::from_secs(30))
        .await
        .expect("extend");
    store
        .complete_with_token("operation", "token-1", Some(b"result".to_vec()))
        .await
        .expect("complete");
    assert_eq!(
        store
            .try_acquire_with_token("operation", "token-2", Duration::from_secs(30))
            .await
            .expect("re-acquire"),
        IdempotencyStatus::Completed(Some(b"result".to_vec()))
    );
}

#[tokio::test]
async fn session_multi_key_scripts_are_cluster_safe() {
    let prefix = unique_prefix("session");
    let store = RedisSessionStore::new(pool_for(&prefix).await)
        .try_with_prefix(prefix)
        .expect("session prefix");

    store
        .save(Session::new(
            rume::now().timestamp().max(0) as u64,
            "session-1",
            "user-1",
            60,
        ))
        .await
        .expect("save");
    // Why: regenerate_id copies the payload to the new key and deletes the old
    // one in a single script, which is exactly the multi-key path.
    let rotated = store.regenerate_id("session-1").await.expect("regenerate");
    assert!(store.load("session-1").await.expect("load old").is_none());
    assert!(store.load(&rotated.id).await.expect("load new").is_some());
    store.destroy(&rotated.id).await.expect("destroy");
}

#[tokio::test]
async fn quota_multi_key_scripts_are_cluster_safe() {
    let prefix = unique_prefix("quota");
    // Why route by the entity-scoped key: the tag is
    // `{len:prefix:len:tenant}`, not just the prefix.
    let namespace = rume::redis::RedisNamespace::new(prefix.clone()).expect("namespace");
    let url =
        containers::redis_cluster_url_for_key(&namespace.entity_scoped("tenant-a", "keys")).await;
    let store = RedisTenantQuotaStore::new(RedisPool::from_url(&url).expect("redis pool"))
        .try_with_prefix(prefix)
        .expect("quota prefix");

    assert!(
        store
            .acquire("tenant-a", 2, Duration::from_secs(30))
            .await
            .expect("acquire 1")
    );
    assert!(
        store
            .acquire("tenant-a", 2, Duration::from_secs(30))
            .await
            .expect("acquire 2")
    );
    assert!(
        !store
            .acquire("tenant-a", 2, Duration::from_secs(30))
            .await
            .expect("acquire over quota")
    );
    store.release("tenant-a").await.expect("release");
    assert!(
        store
            .acquire("tenant-a", 2, Duration::from_secs(30))
            .await
            .expect("acquire after release")
    );
}

#[cfg(feature = "workflow")]
#[tokio::test]
async fn saga_multi_key_scripts_are_cluster_safe() {
    use std::sync::Arc;

    use rume::saga::{RedisSagaStore, Saga, SagaStatus, SagaStore};

    let prefix = unique_prefix("saga");
    let store = Arc::new(
        RedisSagaStore::new(pool_for(&prefix).await)
            .try_with_prefix(prefix)
            .expect("saga prefix"),
    );
    let saga_id = format!("saga-{}", uuid::Uuid::new_v4().simple());
    let saga = Saga::<()>::new("cluster-saga")
        .with_store(Arc::clone(&store) as Arc<dyn SagaStore>)
        .step("step-1", |_| async { Ok(()) }, |_| async { Ok(()) });

    let report = saga.run_with_id(&saga_id, ()).await.expect("run saga");
    assert_eq!(report.status, SagaStatus::Success);
    let record = store
        .load_record(&saga_id)
        .await
        .expect("load record")
        .expect("record exists");
    assert_eq!(record.status, SagaStatus::Success);
}

#[tokio::test]
async fn lock_multi_key_scripts_are_cluster_safe() {
    let prefix = unique_prefix("lock");
    let namespace = rume::redis::RedisNamespace::new(prefix.clone()).expect("namespace");
    let url =
        containers::redis_cluster_url_for_key(&namespace.entity_scoped("resource", "fence")).await;
    let lock = RedisDistributedLock::new(RedisPool::from_url(&url).expect("redis pool"))
        .try_with_prefix(prefix)
        .expect("lock prefix");

    let mut guard = lock
        .acquire("resource", Duration::from_secs(5))
        .await
        .expect("acquire")
        .expect("guard");
    lock.renew(&mut guard, Duration::from_secs(5))
        .await
        .expect("renew");
    assert!(lock.release(guard).await.expect("release"));
}

#[tokio::test]
async fn leader_multi_key_scripts_are_cluster_safe() {
    let prefix = unique_prefix("leader");
    let namespace = rume::redis::RedisNamespace::new(prefix.clone()).expect("namespace");
    let url = containers::redis_cluster_url_for_key(&namespace.entity_scoped("role", "term")).await;
    let elector = RedisLeaderElector::new(RedisPool::from_url(&url).expect("redis pool"))
        .try_with_prefix(prefix)
        .expect("leader prefix");

    let lease = elector
        .try_acquire("role", "candidate", Duration::from_secs(5))
        .await
        .expect("acquire")
        .expect("lease");
    let renewed = elector
        .renew("role", "candidate", lease.term, Duration::from_secs(5))
        .await
        .expect("renew")
        .expect("renewed");
    assert!(
        elector
            .resign("role", "candidate", renewed.term)
            .await
            .expect("resign")
    );
}
