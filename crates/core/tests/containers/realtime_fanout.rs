//! Multi-node realtime, presence, and distributed-event fan-out over one Redis backplane.
//!
//! Complements the single-process backplane tests in `realtime`/`messaging`: here two
//! independent node instances share only a real Redis server, so a message published on
//! one node must cross the wire to a subscriber on the other, and presence registered on
//! one node must be visible from the other.

#![cfg(feature = "redis")]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use rume::events::{DistributedEventBus, Event, EventBus};
use rume::pubsub::RedisPubSub;
use rume::realtime::{RealtimeConfig, RealtimeEvent, RealtimeHub, RealtimeRecv};
use rume_realtime::broadcast::{Member, PresenceStore, RedisPresenceStore};
use serde::{Deserialize, Serialize};

use crate::common;

/// Upper bound for every cross-node wait: a lost message fails as a timeout, never a hang.
const FANOUT_TIMEOUT: Duration = Duration::from_secs(5);

async fn within<F, T>(label: &str, fut: F) -> T
where
    F: Future<Output = T>,
{
    tokio::time::timeout(FANOUT_TIMEOUT, fut)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

#[tokio::test]
async fn realtime_hub_fans_out_across_two_nodes_sharing_redis() {
    let url = common::containers::shared_redis_url().await;
    // Why unique: the shared Redis instance is reused by every container test, and room
    // topics are global (`realtime:{tenant}:{room}`), so a fixed tenant would cross-talk.
    let tenant = format!("fanout-{}", uuid::Uuid::new_v4().simple());
    let room = "lobby";

    // Two independent hubs, each with its own Redis client: only the server is shared.
    let node_a = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(Arc::new(
        RedisPubSub::from_url(&url).expect("node A redis pubsub"),
    ));
    let node_b = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(Arc::new(
        RedisPubSub::from_url(&url).expect("node B redis pubsub"),
    ));
    assert_ne!(
        node_a.node_id(),
        node_b.node_id(),
        "the two hubs must be distinct nodes"
    );

    // Subscribe on B first: this awaits the Redis SUBSCRIBE, so A's later publish
    // cannot be dropped for lack of a listener.
    let mut sub_b = within("node B subscribe", node_b.subscribe(&tenant, room))
        .await
        .expect("subscribe on node B");

    let event = RealtimeEvent::new("fanout", serde_json::json!({ "n": 7 }));
    within(
        "node A publish",
        node_a.publish(&tenant, room, event.clone()),
    )
    .await
    .expect("publish on node A");

    match within("node B receive", sub_b.recv()).await {
        RealtimeRecv::Event(received) => assert_eq!(
            received, event,
            "node B must receive the exact event published on node A"
        ),
        other => panic!("node B expected the fanned-out event, got {other:?}"),
    }

    node_a.initiate_shutdown();
    node_b.initiate_shutdown();
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FanoutProbe {
    seq: u64,
}

impl Event for FanoutProbe {
    // Why unique topic: `DistributedEventBus` publishes on `E::TYPE`, a global Redis
    // topic, so the name must not collide with any other test's event type.
    const TYPE: &'static str = "rume.test.realtime_fanout.probe";
}

#[tokio::test]
async fn distributed_event_bus_fans_out_across_two_nodes_sharing_redis() {
    let url = common::containers::shared_redis_url().await;

    let node_a = DistributedEventBus::new(
        EventBus::new(),
        Arc::new(RedisPubSub::from_url(&url).expect("node A redis pubsub")),
    );
    let node_b = DistributedEventBus::new(
        EventBus::new(),
        Arc::new(RedisPubSub::from_url(&url).expect("node B redis pubsub")),
    );

    // Capture what B's local bus dispatches after the remote event arrives.
    let (tx, rx) = tokio::sync::oneshot::channel::<FanoutProbe>();
    let tx = Arc::new(tokio::sync::Mutex::new(Some(tx)));
    node_b
        .local()
        .subscribe_fn::<FanoutProbe, _, _>(move |event| {
            let tx = Arc::clone(&tx);
            let event = event.clone();
            async move {
                if let Some(sender) = tx.lock().await.take() {
                    let _ = sender.send(event);
                }
                Ok(())
            }
        });

    // The bridge subscribes before returning, so publishing afterwards cannot race it.
    let bridge_b = within("node B bridge", node_b.bridge::<FanoutProbe>())
        .await
        .expect("start node B bridge");

    let expected = FanoutProbe { seq: 42 };
    within("node A publish", node_a.publish(&expected))
        .await
        .expect("publish on node A");

    let received = within("node B local dispatch", rx)
        .await
        .expect("node B oneshot closed without an event");
    assert_eq!(
        received, expected,
        "node B must dispatch the exact event published on node A"
    );

    bridge_b.shutdown().await;
}

#[tokio::test]
async fn presence_registered_on_one_node_is_visible_from_another() {
    let _node = common::containers::shared_redis().await;
    let pool = common::containers::create_isolated_redis_pool().await;
    // Both nodes must use the same namespace to represent one cluster.
    let prefix = format!(
        "rume:test:fanout:presence:{}:",
        uuid::Uuid::new_v4().simple()
    );

    let node_a = RedisPresenceStore::new(rume::redis::RedisPool::new(pool.clone()))
        .try_with_prefix(prefix.clone())
        .expect("node A presence prefix")
        .with_default_ttl(Duration::from_secs(60));
    let node_b = RedisPresenceStore::new(rume::redis::RedisPool::new(pool))
        .try_with_prefix(prefix)
        .expect("node B presence prefix")
        .with_default_ttl(Duration::from_secs(60));

    let channel = "presence-fanout.room";
    let member = Member::new("user-1", serde_json::json!({ "name": "A" }));
    within(
        "node A presence join",
        node_a.join("tenant-a", channel, member.clone()),
    )
    .await
    .expect("join on node A");

    let seen = within(
        "node B presence members",
        node_b.members("tenant-a", channel),
    )
    .await
    .expect("members on node B");
    assert_eq!(
        seen,
        vec![member],
        "a member joined on node A must be visible from node B"
    );

    // Tenant scoping is still enforced across nodes.
    let other_tenant = within(
        "node B other-tenant members",
        node_b.members("tenant-b", channel),
    )
    .await
    .expect("members for another tenant");
    assert!(
        other_tenant.is_empty(),
        "presence must not leak across tenants, got {other_tenant:?}"
    );
}
