//! Realtime broadcasting: typed events, channel authorization, and test doubles.
//!
//! This module bridges [`rume_messaging::events::Event`] with
//! [`RealtimeHub`](crate::realtime::RealtimeHub):
//!
//! - [`Broadcast`] declares the channels and payload of a broadcastable event.
//! - [`BroadcastDispatcher`] delivers an event to each channel's tenant-scoped room.
//! - [`BroadcastJob`] carries a broadcast through a durable [`JobQueue`](rume_messaging::jobs::JobQueue).
//! - [`PresenceStore`] tracks presence members with heartbeat expiry.
//! - [`PresenceConnections`] refcounts presence memberships per socket so a
//!   disconnect only leaves when the last connection closes; its
//!   [`PresenceCleanupService`] applies queued leaves as a supervised runtime service.
//! - [`ChannelRegistry`] authorizes private/presence subscriptions by pattern.
//! - [`broadcasting_auth_router`] serves `POST /broadcasting/auth`.
//! - [`BroadcastFake`] records deliveries for instance-scoped test assertions.
//!
//! Channel names never carry a tenant: the hub scopes every room by
//! `(tenant_id, room)`, and callers always pass the tenant explicitly.

pub mod auth;
pub mod channel;
pub mod dispatcher;
pub mod error;
pub mod event;
pub mod job;
pub mod presence;
pub mod registry;

pub use auth::{
    BroadcastAuthRequest, BroadcastAuthResponse, DEFAULT_BROADCASTING_AUTH_PATH,
    broadcasting_auth_handler, broadcasting_auth_route, broadcasting_auth_router, leave_presence,
};
pub use channel::{Channel, ChannelKind, ChannelNameError, MAX_CHANNEL_WIRE_NAME_LEN};
pub use dispatcher::{
    BoundChannelSend, BroadcastDelivery, BroadcastDispatcher, BroadcastFake, BroadcastOptions,
    BroadcastOutcome, ChannelSend, RecordedBroadcast, presence, private, public,
};
pub use error::BroadcastError;
pub use event::Broadcast;
pub use job::{BroadcastJob, BroadcastJobHandler, DEFAULT_BROADCAST_QUEUE};
pub use presence::{
    DEFAULT_PRESENCE_LEAVE_CAPACITY, DEFAULT_PRESENCE_TTL, InMemoryPresenceStore,
    PresenceCleanupService, PresenceConnections, PresenceError, PresenceMembership,
    PresenceReleaseGuard, PresenceStore, RUME_PRESENCE_MIGRATION_ID, SqlPresenceStore, migrations,
    presence_migration,
};
#[cfg(feature = "redis")]
pub use presence::{REDIS_PRESENCE_KEY_PREFIX, RedisPresenceStore};
pub use registry::{
    BroadcastAuthContext, ChannelAuthorization, ChannelParams, ChannelRegistry, Member,
};
