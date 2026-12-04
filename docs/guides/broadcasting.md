---
title: Broadcasting
description: Typed real-time channels, broadcast events, presence, queued delivery, and the WebSocket/SSE hub.
tags: [broadcasting, realtime, presence, channels, websocket, sse]
crate: rume-realtime
capability: broadcasting
version: 0.1
summary: rume-realtime's broadcast module bridges typed events to tenant-scoped real-time rooms. Channel names are validated centrally, dispatchers deliver immediately or through a job queue, presence stores track members with heartbeat expiry, and the RealtimeHub serves WebSocket and SSE subscribers with optional PubSub fan-out.
---

# Broadcasting

`rume::realtime` re-exports the hub and presence migration; broadcast
dispatchers, channels, and presence stores live in `rume_realtime::broadcast`.
Channels never carry a tenant: the hub scopes rooms by `(tenant_id, room)`.

## Channels

`Channel::public("orders.42")`, `Channel::private("orders.42")`, and
`Channel::presence("teams.7")` produce wire names with no prefix, `private-`, and
`presence-` respectively. `Channel::validate` enforces the shared rules:
non-empty, at most `MAX_CHANNEL_WIRE_NAME_LEN` (200) bytes including the prefix,
no `:` (the hub's room-key separator), no control characters, and public names
may not start with a reserved prefix. `Channel::parse_wire_name` parses and
validates an existing wire name.

## Broadcast events

```rust
use rume_realtime::broadcast::{Broadcast, BroadcastError, Channel};
use rume_messaging::events::Event;

#[derive(Clone, serde::Serialize)]
struct OrderShipped { order_id: i64, internal_note: String }

impl Event for OrderShipped {
    const TYPE: &'static str = "order.shipped";
}

impl Broadcast for OrderShipped {
    fn channels(&self) -> Vec<Channel> {
        vec![Channel::private(format!("orders.{}", self.order_id))]
    }
    fn payload(&self) -> Result<serde_json::Value, BroadcastError> {
        // Explicit projection: internal_note is never sent to clients.
        Ok(serde_json::json!({ "order_id": self.order_id }))
    }
}
```

`Broadcast` extends `Event`. The default `payload` serializes the event; override
it to send an explicit projection. `event_name` defaults to `Event::TYPE`, and
`broadcast_when` returning `false` skips payload serialization and delivery.

## Dispatcher

`BroadcastDispatcher::new(Arc<RealtimeHub>)` validates the tenant and every
channel before any delivery, so an invalid entry never produces a partial
broadcast. It offers `dispatch`, `dispatch_to_others(tenant, event, socket_id)`,
`dispatch_with_options`, `dispatch_queued`, and one-off senders such as
`dispatcher.private("exports.1").to_others("tab-a").send(tenant, "export.progress", json!({}))`.
`BroadcastOptions` carries `except_socket` (`to_others`) and `on_queue`;
`BroadcastOutcome` is `Delivered(count)` or `Queued(job_id)`.

## Queued delivery

`BroadcastJob` (`Job::NAME` is `broadcast`) carries the tenant, event name,
channels, projected payload, optional excluded socket, and queue name
(`DEFAULT_BROADCAST_QUEUE` is `broadcasts`). `BroadcastJobHandler` implements
`JobHandler<BroadcastJob>` and re-validates the tenant and channels on delivery.
This workspace has no after-commit hook, so code inside a database transaction
must enqueue after commit (or through the transactional outbox) itself.

## Channel authorization

`ChannelRegistry::new().private(pattern, callback).presence(pattern, callback)`
maps dot-separated patterns to async authorizers. `{name}` matches exactly one
non-empty segment and placeholder names must be unique. Callbacks return
`ChannelAuthorization::Allowed`, `Denied`, or `Presence(Member)`.

`broadcasting_auth_router` mounts `POST /broadcasting/auth`
(`DEFAULT_BROADCASTING_AUTH_PATH`); `broadcasting_auth_route` mounts it at a
custom path. `RealtimeAuth` resolves the caller from a ticket, `AuthUser`, or
session. Guests get `401`, invalid channel names `400`, and denied or
unregistered private/presence channels `403`. An authorized presence member is
joined when a `PresenceStore` extension is attached; `leave_presence` removes it
on disconnect when the transport can observe it.

## Presence

`PresenceStore` tracks channel members with `join`, `leave`, `members`, and
`heartbeat`. Members expire unless the connection heartbeats them, so a dropped
connection disappears without a background sweeper. Implementations are
`InMemoryPresenceStore` (default TTL 60 seconds), `RedisPresenceStore` (feature
`redis`), and `SqlPresenceStore` with `presence_migration(dialect)` and
`RUME_PRESENCE_MIGRATION_ID`. Every operation takes an explicit tenant.

## Realtime transport

`RealtimeHub` serves `ws_handler` and `sse_handler`. Attach a `PubSub` backplane
with `with_pubsub` for multi-instance fan-out; the hub deduplicates its own
origin node. `RealtimeTicketSigner` (HMAC, minimum 32-byte secret) issues and
verifies tickets bound to a subject, tenant, optional room, and TTL. The
`x-socket-id` header or `socket_id` query parameter is delivery metadata for
`to_others`, never authorization. `RealtimeConfig` defaults are 64 KiB inbound
messages, 256 per-room capacity, a 30-second heartbeat with a 10-second pong
timeout, and a 5-second shutdown drain. On shutdown WebSocket clients receive a
close frame and SSE clients a reconnect event; live view fragments subscribe
through `RealtimeLiveSource` and stream `rume:patch` events (see [Views](views.md)).

## Testing

`BroadcastFake` records deliveries for assertions: `dispatch`, `records`,
`clear`, `assert_broadcasted`, `assert_broadcasted_where`,
`assert_not_broadcasted`, and `assert_nothing_broadcasted`.

## Related

- [Views](views.md)
- [Persistence](persistence.md)
