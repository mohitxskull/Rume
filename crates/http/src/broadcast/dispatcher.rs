//! Broadcast dispatch over [`RealtimeHub`] and the instance-scoped [`BroadcastFake`].

use std::sync::Arc;

use parking_lot::Mutex;
use rume_messaging::events::BoxFuture;
use serde::Serialize;

use crate::broadcast::channel::Channel;
use crate::broadcast::error::BroadcastError;
use crate::broadcast::event::Broadcast;
use crate::realtime::hub::{RealtimeError, RealtimeEvent, RealtimeHub};

/// Low-level delivery seam shared by [`BroadcastDispatcher`] and [`BroadcastFake`].
///
/// `BroadcastDispatcher` publishes through [`RealtimeHub`]; `BroadcastFake`
/// records deliveries for assertions. Application code can depend on this
/// trait (or on `&dyn BroadcastDelivery`) and swap implementations in tests
/// without a process-global fake.
pub trait BroadcastDelivery: Send + Sync + 'static {
    /// Delivers `event` to `channel` inside `tenant_id`.
    fn deliver<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a Channel,
        event: RealtimeEvent,
    ) -> BoxFuture<'a, Result<(), BroadcastError>>;
}

/// Dispatches [`Broadcast`] events to tenant-scoped [`RealtimeHub`] rooms.
///
/// The tenant is always supplied explicitly by the caller; it is never parsed
/// from the channel name. Each channel is validated before any delivery, so an
/// invalid channel never produces a partial broadcast.
#[derive(Debug, Clone)]
pub struct BroadcastDispatcher {
    hub: Arc<RealtimeHub>,
}

impl BroadcastDispatcher {
    /// Creates a dispatcher over `hub`.
    pub fn new(hub: Arc<RealtimeHub>) -> Self {
        Self { hub }
    }

    /// Returns the underlying hub.
    pub fn hub(&self) -> &Arc<RealtimeHub> {
        &self.hub
    }

    /// Dispatches `event` to every channel it declares inside `tenant_id`.
    ///
    /// Returns the number of channels delivered to (zero when
    /// [`Broadcast::broadcast_when`] is `false` or no channels are declared).
    pub async fn dispatch<E>(&self, tenant_id: &str, event: &E) -> Result<usize, BroadcastError>
    where
        E: Broadcast + Serialize,
    {
        dispatch_via(self, tenant_id, event).await
    }
}

impl BroadcastDelivery for BroadcastDispatcher {
    fn deliver<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a Channel,
        event: RealtimeEvent,
    ) -> BoxFuture<'a, Result<(), BroadcastError>> {
        Box::pin(async move {
            channel.validate()?;
            let room = channel.wire_name();
            match self.hub.publish(tenant_id, &room, event).await {
                Ok(_) => Ok(()),
                Err(RealtimeError::ShuttingDown) => Err(BroadcastError::Unavailable),
                // Why: the channel and tenant are validated above, so an identifier
                // rejection can only refer to the tenant here.
                Err(RealtimeError::InvalidIdentifier { .. }) => Err(BroadcastError::InvalidTenant),
                Err(err) => {
                    // Why: log the raw broker/transport error server-side and return an
                    // opaque typed error so it never reaches `Debug`, `Display`, or HTTP.
                    tracing::error!(
                        error = %err,
                        tenant_id,
                        channel_kind = %channel.kind(),
                        "broadcast delivery failed"
                    );
                    Err(BroadcastError::Delivery)
                }
            }
        })
    }
}

/// One recorded broadcast delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedBroadcast {
    /// Tenant the broadcast was scoped to.
    pub tenant_id: String,
    /// Channel the event was delivered to.
    pub channel: Channel,
    /// Delivered real-time event.
    pub event: RealtimeEvent,
}

impl RecordedBroadcast {
    /// Returns the wire event name.
    pub fn event_name(&self) -> &str {
        &self.event.event
    }

    fn matches(&self, tenant_id: &str, channel: &Channel, event_name: &str) -> bool {
        self.tenant_id == tenant_id && &self.channel == channel && self.event_name() == event_name
    }
}

/// Instance-scoped test double recording broadcast deliveries.
///
/// Each `BroadcastFake::new()` owns its records; cloning a fake shares the same
/// records, but separate instances never observe each other, so parallel tests
/// stay isolated without task-local or process-global state.
#[derive(Debug, Clone, Default)]
pub struct BroadcastFake {
    records: Arc<Mutex<Vec<RecordedBroadcast>>>,
}

impl BroadcastFake {
    /// Creates an empty fake.
    pub fn new() -> Self {
        Self::default()
    }

    /// Dispatches `event` into this fake, recording each delivered channel.
    ///
    /// Runs the same validation and `broadcast_when` logic as
    /// [`BroadcastDispatcher::dispatch`].
    pub async fn dispatch<E>(&self, tenant_id: &str, event: &E) -> Result<usize, BroadcastError>
    where
        E: Broadcast + Serialize,
    {
        dispatch_via(self, tenant_id, event).await
    }

    /// Returns a snapshot of every recorded delivery.
    pub fn records(&self) -> Vec<RecordedBroadcast> {
        self.records.lock().clone()
    }

    /// Removes every recorded delivery.
    pub fn clear(&self) {
        self.records.lock().clear();
    }

    /// Asserts that `event_name` was delivered to `channel` in `tenant_id`.
    #[track_caller]
    pub fn assert_broadcasted(&self, tenant_id: &str, channel: &Channel, event_name: &str) {
        let records = self.records.lock();
        assert!(
            records
                .iter()
                .any(|record| record.matches(tenant_id, channel, event_name)),
            "expected broadcast of `{event_name}` on `{}` in tenant `{tenant_id}`, recorded: {records:?}",
            channel.wire_name()
        );
    }

    /// Asserts that at least one recorded delivery matches `predicate`.
    #[track_caller]
    pub fn assert_broadcasted_where(&self, predicate: impl Fn(&RecordedBroadcast) -> bool) {
        let records = self.records.lock();
        assert!(
            records.iter().any(predicate),
            "no recorded broadcast matched the predicate; recorded: {records:?}"
        );
    }

    /// Asserts that `event_name` was **not** delivered to `channel` in `tenant_id`.
    #[track_caller]
    pub fn assert_not_broadcasted(&self, tenant_id: &str, channel: &Channel, event_name: &str) {
        let records = self.records.lock();
        assert!(
            !records
                .iter()
                .any(|record| record.matches(tenant_id, channel, event_name)),
            "unexpected broadcast of `{event_name}` on `{}` in tenant `{tenant_id}`, recorded: {records:?}",
            channel.wire_name()
        );
    }

    /// Asserts that nothing was broadcast.
    #[track_caller]
    pub fn assert_nothing_broadcasted(&self) {
        let records = self.records.lock();
        assert!(
            records.is_empty(),
            "expected no broadcasts, recorded: {records:?}"
        );
    }
}

impl BroadcastDelivery for BroadcastFake {
    fn deliver<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a Channel,
        event: RealtimeEvent,
    ) -> BoxFuture<'a, Result<(), BroadcastError>> {
        Box::pin(async move {
            self.records.lock().push(RecordedBroadcast {
                tenant_id: tenant_id.to_string(),
                channel: channel.clone(),
                event,
            });
            Ok(())
        })
    }
}

async fn dispatch_via<D, E>(
    delivery: &D,
    tenant_id: &str,
    event: &E,
) -> Result<usize, BroadcastError>
where
    D: BroadcastDelivery + ?Sized,
    E: Broadcast + Serialize,
{
    if !event.broadcast_when() {
        return Ok(0);
    }
    RealtimeHub::validate_segment("tenant_id", tenant_id)
        .map_err(|_| BroadcastError::InvalidTenant)?;

    let channels = event.channels();
    if channels.is_empty() {
        return Ok(0);
    }
    // Why: validate every channel up front so an invalid entry cannot leave a
    // partially delivered broadcast behind.
    for channel in &channels {
        channel.validate()?;
    }

    let payload = event.payload()?;
    let event_name = event.event_name();
    let mut delivered = 0usize;
    for channel in &channels {
        delivery
            .deliver(
                tenant_id,
                channel,
                RealtimeEvent::new(event_name, payload.clone()),
            )
            .await?;
        delivered += 1;
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rume_messaging::pubsub::{PubSub, PubSubError, PubSubSubscription};
    use serde_json::json;

    use super::*;
    use crate::broadcast::channel::{ChannelKind, ChannelNameError};
    use crate::realtime::hub::{RealtimeConfig, RealtimeRecv};

    #[derive(Debug, Clone, Serialize)]
    struct OrderShipped {
        order_id: i64,
        internal_note: String,
    }

    impl rume_messaging::events::Event for OrderShipped {
        const TYPE: &'static str = "order.shipped";
    }

    impl Broadcast for OrderShipped {
        fn channels(&self) -> Vec<Channel> {
            vec![
                Channel::private(format!("orders.{}", self.order_id)),
                Channel::private("users.1"),
            ]
        }

        fn payload(&self) -> Result<serde_json::Value, BroadcastError> {
            Ok(json!({ "order_id": self.order_id }))
        }
    }

    #[derive(Debug, Clone, Serialize)]
    struct LobbyPing {
        n: i64,
    }

    impl rume_messaging::events::Event for LobbyPing {
        const TYPE: &'static str = "lobby.ping";
    }

    impl Broadcast for LobbyPing {
        fn channels(&self) -> Vec<Channel> {
            vec![Channel::public("lobby")]
        }
    }

    #[derive(Debug, Clone, Serialize)]
    struct Silent;

    impl rume_messaging::events::Event for Silent {
        const TYPE: &'static str = "silent";
    }

    impl Broadcast for Silent {
        fn channels(&self) -> Vec<Channel> {
            vec![Channel::public("lobby")]
        }

        fn broadcast_when(&self) -> bool {
            false
        }
    }

    #[derive(Debug, Clone, Serialize)]
    struct BadChannel;

    impl rume_messaging::events::Event for BadChannel {
        const TYPE: &'static str = "bad.channel";
    }

    impl Broadcast for BadChannel {
        fn channels(&self) -> Vec<Channel> {
            vec![Channel::private("bad:name")]
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dispatcher_publishes_each_channel_in_the_explicit_tenant() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let mut orders = hub
            .subscribe("acme", "private-orders.42")
            .await
            .expect("orders");
        let mut users = hub
            .subscribe("acme", "private-users.1")
            .await
            .expect("users");
        let mut other_tenant = hub
            .subscribe("other", "private-orders.42")
            .await
            .expect("other tenant");

        let dispatcher = BroadcastDispatcher::new(Arc::clone(&hub));
        let delivered = dispatcher
            .dispatch(
                "acme",
                &OrderShipped {
                    order_id: 42,
                    internal_note: "never sent".to_string(),
                },
            )
            .await
            .expect("dispatch");
        assert_eq!(delivered, 2);

        for sub in [&mut orders, &mut users] {
            let RealtimeRecv::Event(event) = sub.recv().await else {
                panic!("expected event");
            };
            assert_eq!(event.event, "order.shipped");
            assert_eq!(event.data, json!({ "order_id": 42 }));
            assert!(
                !event.data.to_string().contains("never sent"),
                "payload must be the explicit projection"
            );
        }

        assert!(
            tokio::time::timeout(Duration::from_secs(1), other_tenant.recv())
                .await
                .is_err(),
            "another tenant must not receive the broadcast"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dispatcher_uses_the_serialized_payload_by_default() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let mut sub = hub.subscribe("acme", "lobby").await.expect("subscribe");
        let dispatcher = BroadcastDispatcher::new(hub);

        assert_eq!(
            dispatcher
                .dispatch("acme", &LobbyPing { n: 3 })
                .await
                .expect("dispatch"),
            1
        );
        let RealtimeRecv::Event(event) = sub.recv().await else {
            panic!("expected event");
        };
        assert_eq!(event.event, "lobby.ping");
        assert_eq!(event.data, json!({ "n": 3 }));
    }

    #[tokio::test(start_paused = true)]
    async fn broadcast_when_false_skips_delivery() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let mut sub = hub.subscribe("acme", "lobby").await.expect("subscribe");
        let dispatcher = BroadcastDispatcher::new(hub);

        assert_eq!(
            dispatcher
                .dispatch("acme", &Silent)
                .await
                .expect("dispatch"),
            0
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), sub.recv())
                .await
                .is_err(),
            "silent events must not be delivered"
        );
    }

    #[tokio::test]
    async fn dispatcher_rejects_invalid_channels_and_tenants() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let dispatcher = BroadcastDispatcher::new(hub);

        assert_eq!(
            dispatcher.dispatch("acme", &BadChannel).await,
            Err(BroadcastError::InvalidChannel {
                kind: ChannelKind::Private,
                reason: ChannelNameError::ReservedSeparator,
            })
        );
        assert_eq!(
            dispatcher.dispatch("bad:tenant", &LobbyPing { n: 1 }).await,
            Err(BroadcastError::InvalidTenant)
        );
    }

    #[tokio::test]
    async fn dispatcher_maps_shutdown_to_unavailable() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        hub.initiate_shutdown();
        let dispatcher = BroadcastDispatcher::new(hub);

        assert_eq!(
            dispatcher.dispatch("acme", &LobbyPing { n: 1 }).await,
            Err(BroadcastError::Unavailable)
        );
    }

    #[derive(Debug)]
    struct FailingPubSub;

    impl PubSub for FailingPubSub {
        fn publish<'a>(
            &'a self,
            _topic: &'a str,
            _payload: &'a [u8],
        ) -> rume_messaging::pubsub::BoxFuture<'a, Result<(), PubSubError>> {
            Box::pin(async {
                Err(PubSubError::Transport(
                    "redis://admin:s3cr3t@10.0.4.12:6379 refused".to_string(),
                ))
            })
        }

        fn subscribe<'a>(
            &'a self,
            _topic: &'a str,
        ) -> rume_messaging::pubsub::BoxFuture<'a, Result<Box<dyn PubSubSubscription>, PubSubError>>
        {
            Box::pin(async { Err(PubSubError::Transport("unavailable".to_string())) })
        }
    }

    #[tokio::test]
    async fn dispatcher_redacts_raw_broker_errors() {
        let hub = Arc::new(
            RealtimeHub::new(RealtimeConfig::default()).with_pubsub(Arc::new(FailingPubSub)),
        );
        let dispatcher = BroadcastDispatcher::new(hub);

        let err = dispatcher
            .dispatch("acme", &LobbyPing { n: 1 })
            .await
            .expect_err("delivery must fail");
        assert_eq!(err, BroadcastError::Delivery);
        for rendered in [err.to_string(), format!("{err:?}")] {
            assert!(
                !rendered.contains("s3cr3t") && !rendered.contains("10.0.4.12"),
                "raw broker error leaked: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn fake_records_dispatches_and_isolates_instances() {
        let fake = BroadcastFake::new();
        let other = BroadcastFake::new();

        fake.dispatch(
            "acme",
            &OrderShipped {
                order_id: 42,
                internal_note: String::new(),
            },
        )
        .await
        .expect("dispatch");

        fake.assert_broadcasted("acme", &Channel::private("orders.42"), "order.shipped");
        fake.assert_broadcasted_where(|record| {
            record.tenant_id == "acme" && record.event.data == json!({ "order_id": 42 })
        });
        fake.assert_not_broadcasted("acme", &Channel::private("orders.7"), "order.shipped");
        fake.assert_not_broadcasted("other", &Channel::private("orders.42"), "order.shipped");
        other.assert_nothing_broadcasted();
    }

    #[tokio::test]
    async fn fake_respects_broadcast_when_and_clear() {
        let fake = BroadcastFake::new();
        fake.dispatch("acme", &Silent).await.expect("dispatch");
        fake.assert_nothing_broadcasted();

        fake.dispatch("acme", &LobbyPing { n: 1 })
            .await
            .expect("dispatch");
        fake.assert_broadcasted("acme", &Channel::public("lobby"), "lobby.ping");
        fake.clear();
        fake.assert_nothing_broadcasted();
    }
}
