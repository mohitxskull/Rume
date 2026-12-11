//! Broadcast dispatch over [`RealtimeHub`], queued delivery, one-off sends,
//! presence, and the instance-scoped [`BroadcastFake`].
//!
//! Queued delivery uses the optional [`JobQueue`] attached with
//! [`BroadcastDispatcher::with_queue`]. This workspace has no after-commit hook,
//! so dispatch does **not** register a transaction callback: callers that are
//! inside a database transaction must enqueue after commit (or through the
//! transactional outbox) themselves.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rume_messaging::events::BoxFuture;
use rume_messaging::jobs::{JobError, JobQueue, RawJob};
use serde::Serialize;
use serde_json::Value;

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::error::BroadcastError;
use crate::broadcast::event::Broadcast;
use crate::broadcast::job::{BroadcastJob, DEFAULT_BROADCAST_QUEUE};
use crate::broadcast::presence::{PresenceError, PresenceStore};
use crate::broadcast::registry::Member;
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

/// Result of a dispatch that may be delivered immediately or queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BroadcastOutcome {
    /// The event was delivered immediately to this many channels.
    Delivered(usize),
    /// The event was enqueued as a [`BroadcastJob`] with this job ID.
    Queued(String),
}

/// Optional routing for a broadcast dispatch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BroadcastOptions {
    except_socket: Option<String>,
    queue: Option<String>,
}

impl BroadcastOptions {
    /// Creates empty options (immediate delivery, no exclusion).
    pub fn new() -> Self {
        Self::default()
    }

    /// Excludes the connection identified by `socket_id` (`to_others`).
    pub fn except_socket(mut self, socket_id: impl Into<String>) -> Self {
        self.except_socket = Some(socket_id.into());
        self
    }

    /// Routes delivery through the named job queue instead of publishing now.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    /// Returns the excluded socket ID, if any.
    pub fn excluded_socket(&self) -> Option<&str> {
        self.except_socket.as_deref()
    }

    /// Returns the target queue name, if queued delivery was requested.
    pub fn queue_name(&self) -> Option<&str> {
        self.queue.as_deref()
    }
}

/// Dispatches [`Broadcast`] events to tenant-scoped [`RealtimeHub`] rooms,
/// optionally through a [`JobQueue`] and with presence tracking.
///
/// The tenant is always supplied explicitly by the caller; it is never parsed
/// from the channel name. Each channel is validated before any delivery, so an
/// invalid channel never produces a partial broadcast.
#[derive(Clone)]
pub struct BroadcastDispatcher {
    hub: Arc<RealtimeHub>,
    queue: Option<Arc<dyn JobQueue>>,
    presence: Option<Arc<dyn PresenceStore>>,
}

impl fmt::Debug for BroadcastDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BroadcastDispatcher")
            .field("queue_configured", &self.queue.is_some())
            .field("presence_configured", &self.presence.is_some())
            .finish_non_exhaustive()
    }
}

impl BroadcastDispatcher {
    /// Creates a dispatcher over `hub`.
    pub fn new(hub: Arc<RealtimeHub>) -> Self {
        Self {
            hub,
            queue: None,
            presence: None,
        }
    }

    /// Attaches a job queue for queued delivery.
    pub fn with_queue(mut self, queue: Arc<dyn JobQueue>) -> Self {
        self.queue = Some(queue);
        self
    }

    /// Attaches a presence store for presence-channel membership.
    pub fn with_presence(mut self, presence: Arc<dyn PresenceStore>) -> Self {
        self.presence = Some(presence);
        self
    }

    /// Returns the underlying hub.
    pub fn hub(&self) -> &Arc<RealtimeHub> {
        &self.hub
    }

    /// Returns the configured job queue, if any.
    pub fn queue(&self) -> Option<&Arc<dyn JobQueue>> {
        self.queue.as_ref()
    }

    /// Returns the configured presence store, if any.
    pub fn presence_store(&self) -> Option<&Arc<dyn PresenceStore>> {
        self.presence.as_ref()
    }

    /// Dispatches `event` to every channel it declares inside `tenant_id`.
    ///
    /// Returns the number of channels delivered to (zero when
    /// [`Broadcast::broadcast_when`] is `false` or no channels are declared).
    pub async fn dispatch<E>(&self, tenant_id: &str, event: &E) -> Result<usize, BroadcastError>
    where
        E: Broadcast + Serialize,
    {
        dispatch_via(self, tenant_id, event, None).await
    }

    /// Dispatches `event` to every channel except the connection `socket_id`.
    ///
    /// Exclusion is delivery-only: it never skips validation or authorization.
    pub async fn dispatch_to_others<E>(
        &self,
        tenant_id: &str,
        event: &E,
        socket_id: &str,
    ) -> Result<usize, BroadcastError>
    where
        E: Broadcast + Serialize,
    {
        dispatch_via(self, tenant_id, event, Some(socket_id)).await
    }

    /// Dispatches with explicit [`BroadcastOptions`].
    ///
    /// When a queue is requested the event is enqueued as a [`BroadcastJob`];
    /// otherwise it is published immediately.
    pub async fn dispatch_with_options<E>(
        &self,
        tenant_id: &str,
        event: &E,
        options: &BroadcastOptions,
    ) -> Result<BroadcastOutcome, BroadcastError>
    where
        E: Broadcast + Serialize,
    {
        if !event.broadcast_when() {
            return Ok(BroadcastOutcome::Delivered(0));
        }
        RealtimeHub::validate_segment("tenant_id", tenant_id).map_err(|err| {
            tracing::debug!(error = %err, "invalid broadcast tenant id");
            BroadcastError::InvalidTenant
        })?;

        let channels = event.channels();
        if channels.is_empty() {
            return Ok(BroadcastOutcome::Delivered(0));
        }
        // Why: validate every channel up front so an invalid entry cannot leave
        // a partially delivered (or partially queued) broadcast behind.
        for channel in &channels {
            channel.validate()?;
        }
        let payload = event.payload()?;
        let event_name = event.event_name();

        if let Some(queue_name) = options.queue_name() {
            let mut job =
                BroadcastJob::new(tenant_id, event_name, channels, payload).with_queue(queue_name);
            if let Some(socket_id) = options.excluded_socket() {
                job = job.with_except_socket(socket_id);
            }
            let id = self.enqueue(job).await?;
            return Ok(BroadcastOutcome::Queued(id));
        }

        let mut delivered = 0usize;
        for channel in &channels {
            self.deliver_with(tenant_id, channel, event_name, payload.clone(), options)
                .await?;
            delivered += 1;
        }
        Ok(BroadcastOutcome::Delivered(delivered))
    }

    /// Enqueues `event` on the default broadcast queue.
    pub async fn dispatch_queued<E>(
        &self,
        tenant_id: &str,
        event: &E,
    ) -> Result<BroadcastOutcome, BroadcastError>
    where
        E: Broadcast + Serialize,
    {
        self.dispatch_with_options(
            tenant_id,
            event,
            &BroadcastOptions::new().on_queue(DEFAULT_BROADCAST_QUEUE),
        )
        .await
    }

    /// Returns a fluent one-off sender bound to this dispatcher.
    pub fn channel(&self, channel: Channel) -> BoundChannelSend<'_> {
        BoundChannelSend {
            dispatcher: self,
            send: ChannelSend::new(channel),
        }
    }

    /// Returns a fluent one-off public-channel sender.
    pub fn public(&self, name: impl Into<String>) -> BoundChannelSend<'_> {
        self.channel(Channel::public(name))
    }

    /// Returns a fluent one-off private-channel sender.
    pub fn private(&self, name: impl Into<String>) -> BoundChannelSend<'_> {
        self.channel(Channel::private(name))
    }

    /// Returns a fluent one-off presence-channel sender.
    pub fn presence(&self, name: impl Into<String>) -> BoundChannelSend<'_> {
        self.channel(Channel::presence(name))
    }

    /// Sends a one-off event to a single channel.
    pub async fn send_channel(
        &self,
        tenant_id: &str,
        channel: &Channel,
        event: impl Into<String>,
        payload: Value,
        options: &BroadcastOptions,
    ) -> Result<BroadcastOutcome, BroadcastError> {
        RealtimeHub::validate_segment("tenant_id", tenant_id).map_err(|err| {
            tracing::debug!(error = %err, "invalid broadcast tenant id");
            BroadcastError::InvalidTenant
        })?;
        channel.validate()?;
        let event_name = event.into();

        if let Some(queue_name) = options.queue_name() {
            let mut job = BroadcastJob::new(tenant_id, event_name, vec![channel.clone()], payload)
                .with_queue(queue_name);
            if let Some(socket_id) = options.excluded_socket() {
                job = job.with_except_socket(socket_id);
            }
            let id = self.enqueue(job).await?;
            return Ok(BroadcastOutcome::Queued(id));
        }

        self.deliver_with(tenant_id, channel, &event_name, payload, options)
            .await?;
        Ok(BroadcastOutcome::Delivered(1))
    }

    async fn deliver_with(
        &self,
        tenant_id: &str,
        channel: &Channel,
        event_name: &str,
        payload: Value,
        options: &BroadcastOptions,
    ) -> Result<(), BroadcastError> {
        let mut event = RealtimeEvent::new(event_name, payload);
        if let Some(socket_id) = options.excluded_socket() {
            event = event.except_socket(socket_id);
        }
        self.deliver(tenant_id, channel, event).await
    }

    async fn enqueue(&self, job: BroadcastJob) -> Result<String, BroadcastError> {
        let queue = self
            .queue
            .as_ref()
            .ok_or(BroadcastError::QueueUnavailable)?;
        let trace_context = rume_observability::TraceContext::current().map(|tc| tc.to_string());
        let raw = RawJob::from_job(job, trace_context).map_err(|err| {
            tracing::error!(error = %err, "failed to serialize broadcast job");
            BroadcastError::Payload
        })?;
        queue.enqueue_raw(raw, Duration::ZERO).await.map_err(|err| {
            // Why: queue errors can contain connection strings or SQL details;
            // log them server-side and return an opaque typed error.
            tracing::error!(error = %err, "failed to enqueue broadcast job");
            match err {
                JobError::QueueClosed => BroadcastError::Unavailable,
                _ => BroadcastError::Delivery,
            }
        })
    }

    /// Joins `member` to a presence channel and publishes `presence.joined`.
    pub async fn join_presence(
        &self,
        tenant_id: &str,
        channel: &Channel,
        member: Member,
    ) -> Result<(), PresenceError> {
        let store = self.presence.as_ref().ok_or(PresenceError::Unavailable)?;
        presence_channel(channel)?;
        let room = channel.wire_name();
        let payload = serde_json::json!({ "channel": &room, "member": &member });
        store.join(tenant_id, &room, member).await?;
        self.publish_presence(tenant_id, &room, "presence.joined", payload)
            .await
    }

    /// Removes `member_id` from a presence channel and publishes `presence.left`.
    pub async fn leave_presence(
        &self,
        tenant_id: &str,
        channel: &Channel,
        member_id: &str,
    ) -> Result<(), PresenceError> {
        let store = self.presence.as_ref().ok_or(PresenceError::Unavailable)?;
        presence_channel(channel)?;
        let room = channel.wire_name();
        store.leave(tenant_id, &room, member_id).await?;
        let payload = serde_json::json!({ "channel": &room, "member_id": member_id });
        self.publish_presence(tenant_id, &room, "presence.left", payload)
            .await
    }

    /// Extends a presence member's TTL.
    pub async fn heartbeat_presence(
        &self,
        tenant_id: &str,
        channel: &Channel,
        member_id: &str,
        ttl: Duration,
    ) -> Result<(), PresenceError> {
        let store = self.presence.as_ref().ok_or(PresenceError::Unavailable)?;
        presence_channel(channel)?;
        store
            .heartbeat(tenant_id, &channel.wire_name(), member_id, ttl)
            .await
    }

    /// Returns the unexpired members of a presence channel.
    pub async fn presence_members(
        &self,
        tenant_id: &str,
        channel: &Channel,
    ) -> Result<Vec<Member>, PresenceError> {
        let store = self.presence.as_ref().ok_or(PresenceError::Unavailable)?;
        presence_channel(channel)?;
        store.members(tenant_id, &channel.wire_name()).await
    }

    async fn publish_presence(
        &self,
        tenant_id: &str,
        room: &str,
        event_name: &str,
        payload: Value,
    ) -> Result<(), PresenceError> {
        self.hub
            .publish(tenant_id, room, RealtimeEvent::new(event_name, payload))
            .await
            .map(|_| ())
            .map_err(|err| {
                tracing::error!(
                    error = %err,
                    tenant_id,
                    event = event_name,
                    "failed to publish presence event"
                );
                PresenceError::Backend
            })
    }
}

fn presence_channel(channel: &Channel) -> Result<(), PresenceError> {
    if channel.kind() != ChannelKind::Presence {
        return Err(PresenceError::InvalidChannel);
    }
    channel.validate().map_err(|err| {
        tracing::debug!(error = %err, "invalid presence channel");
        PresenceError::InvalidChannel
    })
}

/// Fluent one-off broadcast to a single channel.
#[derive(Debug, Clone)]
pub struct ChannelSend {
    channel: Channel,
    options: BroadcastOptions,
}

impl ChannelSend {
    /// Creates a one-off sender for `channel`.
    pub fn new(channel: Channel) -> Self {
        Self {
            channel,
            options: BroadcastOptions::new(),
        }
    }

    /// Returns the target channel.
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// Excludes `socket_id` from delivery.
    pub fn to_others(mut self, socket_id: impl Into<String>) -> Self {
        self.options = self.options.except_socket(socket_id);
        self
    }

    /// Routes the send through a named job queue.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.options = self.options.on_queue(queue);
        self
    }

    /// Sends `event` with `payload` through `dispatcher`.
    pub async fn send(
        self,
        dispatcher: &BroadcastDispatcher,
        tenant_id: &str,
        event: impl Into<String>,
        payload: Value,
    ) -> Result<BroadcastOutcome, BroadcastError> {
        dispatcher
            .send_channel(tenant_id, &self.channel, event, payload, &self.options)
            .await
    }
}

/// A [`ChannelSend`] bound to a dispatcher, so `send` needs no dispatcher argument.
#[derive(Debug)]
pub struct BoundChannelSend<'a> {
    dispatcher: &'a BroadcastDispatcher,
    send: ChannelSend,
}

impl BoundChannelSend<'_> {
    /// Returns the target channel.
    pub fn channel(&self) -> &Channel {
        self.send.channel()
    }

    /// Excludes `socket_id` from delivery.
    pub fn to_others(mut self, socket_id: impl Into<String>) -> Self {
        self.send = self.send.to_others(socket_id);
        self
    }

    /// Routes the send through a named job queue.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.send = self.send.on_queue(queue);
        self
    }

    /// Sends `event` with `payload` in `tenant_id`.
    pub async fn send(
        self,
        tenant_id: &str,
        event: impl Into<String>,
        payload: Value,
    ) -> Result<BroadcastOutcome, BroadcastError> {
        self.send
            .send(self.dispatcher, tenant_id, event, payload)
            .await
    }
}

/// Creates a one-off public-channel sender: `public("lobby").send(&dispatcher, ..)`.
pub fn public(name: impl Into<String>) -> ChannelSend {
    ChannelSend::new(Channel::public(name))
}

/// Creates a one-off private-channel sender.
pub fn private(name: impl Into<String>) -> ChannelSend {
    ChannelSend::new(Channel::private(name))
}

/// Creates a one-off presence-channel sender.
pub fn presence(name: impl Into<String>) -> ChannelSend {
    ChannelSend::new(Channel::presence(name))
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
        dispatch_via(self, tenant_id, event, None).await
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
    except_socket: Option<&str>,
) -> Result<usize, BroadcastError>
where
    D: BroadcastDelivery + ?Sized,
    E: Broadcast + Serialize,
{
    if !event.broadcast_when() {
        return Ok(0);
    }
    RealtimeHub::validate_segment("tenant_id", tenant_id).map_err(|err| {
        tracing::debug!(error = %err, "invalid broadcast tenant id");
        BroadcastError::InvalidTenant
    })?;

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
        let mut realtime = RealtimeEvent::new(event_name, payload.clone());
        if let Some(socket_id) = except_socket {
            realtime = realtime.except_socket(socket_id);
        }
        delivery.deliver(tenant_id, channel, realtime).await?;
        delivered += 1;
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rume_foundation::time::monotonic_now;

    use rume_messaging::jobs::{Job, JobContext, JobError, JobHandler, JobQueue, QueuedJob};
    use rume_messaging::pubsub::{PubSub, PubSubError, PubSubSubscription};
    use serde_json::json;

    use super::*;
    use crate::broadcast::channel::{ChannelKind, ChannelNameError};
    use crate::broadcast::job::BroadcastJobHandler;
    use crate::broadcast::presence::InMemoryPresenceStore;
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

    #[derive(Debug, Default)]
    struct RecordingQueue {
        jobs: Mutex<Vec<QueuedJob>>,
    }

    impl RecordingQueue {
        fn jobs(&self) -> Vec<QueuedJob> {
            self.jobs.lock().clone()
        }
    }

    impl JobQueue for RecordingQueue {
        fn enqueue_delayed_with_trace<J: Job>(
            &self,
            job: J,
            delay: Duration,
            trace_context: Option<String>,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            let raw = match RawJob::from_job(job, trace_context) {
                Ok(raw) => raw,
                Err(err) => return Box::pin(async move { Err(err) }),
            };
            self.enqueue_raw(raw, delay)
        }

        fn enqueue_raw(
            &self,
            job: RawJob,
            delay: Duration,
        ) -> BoxFuture<'_, Result<String, JobError>> {
            let id = rume_foundation::id::uuid_v4().to_string();
            self.jobs.lock().push(QueuedJob {
                id: id.clone(),
                name: job.name,
                queue: job.queue,
                priority: job.priority,
                payload: job.payload,
                attempt: 0,
                retry_policy: job.retry_policy,
                timeout: job.timeout,
                idempotency_key: job.idempotency_key,
                tenant_id: job.tenant_id,
                assigned_worker: None,
                lease_token: None,
                available_at: monotonic_now() + delay,
                lease_duration: Duration::from_secs(60),
                trace_context: job.trace_context,
            });
            Box::pin(async move { Ok(id) })
        }

        fn dequeue_for(
            &self,
            _worker_id: &str,
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }

        fn dequeue_excluding(
            &self,
            _worker_id: &str,
            _excluded_queues: &[String],
        ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
            Box::pin(async { Ok(None) })
        }

        fn reclaim_abandoned_jobs(
            &self,
            _dead_workers: &[String],
        ) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }

        fn ack(
            &self,
            _job_id: &str,
            _lease_token: &rume_data::coordination::LeaseToken,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }

        fn nack(
            &self,
            _job: QueuedJob,
            _lease_token: &str,
            _delay: Duration,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }

        fn dead_letter(
            &self,
            _job: QueuedJob,
            _lease_token: &str,
            _reason: String,
        ) -> BoxFuture<'_, Result<(), JobError>> {
            Box::pin(async { Ok(()) })
        }

        fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }

        fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
            Box::pin(async { Ok(0) })
        }
    }

    #[tokio::test]
    async fn queued_dispatch_round_trips_through_the_queue_and_handler() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let queue = Arc::new(RecordingQueue::default());
        let dispatcher = BroadcastDispatcher::new(Arc::clone(&hub)).with_queue(queue.clone());

        let outcome = dispatcher
            .dispatch_queued(
                "acme",
                &OrderShipped {
                    order_id: 42,
                    internal_note: "never sent".to_string(),
                },
            )
            .await
            .expect("enqueue");
        let job_id = match outcome {
            BroadcastOutcome::Queued(id) => id,
            other => panic!("expected queued outcome, got {other:?}"),
        };

        let queued = queue.jobs();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].name, BroadcastJob::NAME);
        assert_eq!(queued[0].tenant_id.as_deref(), Some("acme"));
        assert_eq!(queued[0].queue, DEFAULT_BROADCAST_QUEUE);

        let job: BroadcastJob =
            serde_json::from_slice(&queued[0].payload).expect("broadcast job payload");
        assert_eq!(job.event, "order.shipped");
        assert!(
            !job.payload.to_string().contains("never sent"),
            "queued payload must stay the explicit projection"
        );

        let fake = BroadcastFake::new();
        let handler = BroadcastJobHandler::new(Arc::new(fake.clone()));
        handler
            .handle(&JobContext::new(job_id, 1, 3), job)
            .await
            .expect("handle");

        fake.assert_broadcasted("acme", &Channel::private("orders.42"), "order.shipped");
        fake.assert_broadcasted("acme", &Channel::private("users.1"), "order.shipped");
        fake.assert_not_broadcasted("other", &Channel::private("orders.42"), "order.shipped");
    }

    #[tokio::test]
    async fn queued_dispatch_requires_a_configured_queue() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let dispatcher = BroadcastDispatcher::new(hub);
        assert_eq!(
            dispatcher
                .dispatch_queued("acme", &LobbyPing { n: 1 })
                .await,
            Err(BroadcastError::QueueUnavailable)
        );
    }

    #[tokio::test]
    async fn dispatch_to_others_sets_exclusion_metadata() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let mut sub = hub.subscribe("acme", "lobby").await.expect("subscribe");
        let dispatcher = BroadcastDispatcher::new(Arc::clone(&hub));

        assert_eq!(
            dispatcher
                .dispatch_to_others("acme", &LobbyPing { n: 1 }, "tab-a")
                .await
                .expect("dispatch"),
            1
        );
        let RealtimeRecv::Event(event) = sub.recv().await else {
            panic!("expected event");
        };
        assert!(event.is_excluded_for("tab-a"));
        assert!(!event.is_excluded_for("tab-b"));
        assert_eq!(event.data, json!({ "n": 1 }));
    }

    #[tokio::test]
    async fn one_off_channel_send_reuses_the_dispatcher() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let mut exports = hub
            .subscribe("acme", "private-exports.1")
            .await
            .expect("subscribe");
        let dispatcher = BroadcastDispatcher::new(Arc::clone(&hub));

        let outcome = dispatcher
            .private("exports.1")
            .to_others("tab-a")
            .send("acme", "export.progress", json!({ "percent": 75 }))
            .await
            .expect("send");
        assert_eq!(outcome, BroadcastOutcome::Delivered(1));

        let RealtimeRecv::Event(event) = exports.recv().await else {
            panic!("expected event");
        };
        assert_eq!(event.event, "export.progress");
        assert_eq!(event.data, json!({ "percent": 75 }));
        assert!(event.is_excluded_for("tab-a"));

        let mut lobby = hub.subscribe("acme", "lobby").await.expect("subscribe");
        public("lobby")
            .send(&dispatcher, "acme", "hello", json!({ "ok": true }))
            .await
            .expect("send public");
        let RealtimeRecv::Event(event) = lobby.recv().await else {
            panic!("expected event");
        };
        assert_eq!(event.event, "hello");
    }

    #[tokio::test]
    async fn one_off_channel_send_can_queue() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let queue = Arc::new(RecordingQueue::default());
        let dispatcher = BroadcastDispatcher::new(hub).with_queue(queue.clone());

        let outcome = private("exports.1")
            .on_queue("fast")
            .send(&dispatcher, "acme", "export.progress", json!({}))
            .await
            .expect("queue");
        assert!(matches!(outcome, BroadcastOutcome::Queued(_)));
        let queued = queue.jobs();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].queue, "fast");
    }

    #[tokio::test]
    async fn presence_join_leave_publish_events_and_scope_tenants() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let mut sub = hub
            .subscribe("acme", "presence-teams.7")
            .await
            .expect("subscribe");
        let dispatcher = BroadcastDispatcher::new(Arc::clone(&hub))
            .with_presence(Arc::new(InMemoryPresenceStore::default()));
        let channel = Channel::presence("teams.7");
        let member = Member::new("user-1", json!({ "name": "A" }));

        dispatcher
            .join_presence("acme", &channel, member.clone())
            .await
            .expect("join");
        let RealtimeRecv::Event(joined) = sub.recv().await else {
            panic!("expected presence join event");
        };
        assert_eq!(joined.event, "presence.joined");
        assert_eq!(joined.data["member"]["id"], "user-1");
        assert_eq!(
            dispatcher
                .presence_members("acme", &channel)
                .await
                .expect("members"),
            vec![member]
        );
        assert!(
            dispatcher
                .presence_members("other", &channel)
                .await
                .expect("other tenant")
                .is_empty(),
            "presence must never leak across tenants"
        );

        dispatcher
            .leave_presence("acme", &channel, "user-1")
            .await
            .expect("leave");
        let RealtimeRecv::Event(left) = sub.recv().await else {
            panic!("expected presence leave event");
        };
        assert_eq!(left.event, "presence.left");
        assert!(
            dispatcher
                .presence_members("acme", &channel)
                .await
                .expect("members")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn presence_methods_require_a_store_and_a_presence_channel() {
        let hub = Arc::new(RealtimeHub::new(RealtimeConfig::default()));
        let without_store = BroadcastDispatcher::new(Arc::clone(&hub));
        assert_eq!(
            without_store
                .presence_members("acme", &Channel::presence("teams.7"))
                .await,
            Err(PresenceError::Unavailable)
        );

        let dispatcher =
            BroadcastDispatcher::new(hub).with_presence(Arc::new(InMemoryPresenceStore::default()));
        assert_eq!(
            dispatcher
                .presence_members("acme", &Channel::private("teams.7"))
                .await,
            Err(PresenceError::InvalidChannel)
        );
    }
}
