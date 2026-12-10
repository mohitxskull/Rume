---
title: Realtime
description: WebSocket and SSE transport, channels, presence, tickets, and distributed fan-out.
tags: [realtime, websocket, sse, presence, broadcasting, channels]
crate: rume-realtime
capability: realtime
version: 0.1
summary: rume-realtime provides a RealtimeHub for WebSocket and SSE connections, channel subscriptions, presence tracking, signed connection tickets, and optional distributed fan-out. Connections and channels are explicit values registered on the application, and the hub drains on shutdown.
---

# Realtime

`RealtimeHub` owns connections, channel subscriptions, and presence. It is a
value you create and mount; there is no global socket registry.

```rust
use rume::realtime::{RealtimeConfig, RealtimeHub};

let hub = RealtimeHub::new(RealtimeConfig::default());
let app = app.realtime(hub.clone());
```

The builder attaches the hub for graceful shutdown, and the transport helpers
(`ws_handler`, `sse_handler`) mount the `/ws/{room}` and `/sse/{room}` endpoints.

## Channels and events

Publish an event to a channel:

```rust
use rume::realtime::RealtimeEvent;

hub.publish(
    "default",
    "items",
    RealtimeEvent {
        event: "item.created".into(),
        data: serde_json::json!({ "id": "item_1" }),
        id: None,
        socket_id: None,
    },
)
.await?;
```

Subscribers receive it by channel. Presence tracks who is currently connected
to a channel and is migrated by the registered presence migration.

## Tickets

`RealtimeTicketSigner` issues short-lived, signed tickets. A connection
presents a ticket instead of a long-lived credential; an unsigned or expired
request is rejected with 401 before the socket upgrades.

```rust
let signer = rume::realtime::RealtimeTicketSigner::new(b"at-least-32-bytes-of-secret-key")?;
let ticket = signer.issue("user-1", "default", Some("items".into()), 60)?;
```

## Distributed fan-out

With Redis or Postgres pub/sub enabled, events published on one instance reach
subscribers on the others. Tenant and channel prefixes keep namespaces isolated.

## Failure handling

- Rejected tickets and malformed frames close the connection.
- Slow consumers are bounded; the hub does not grow without limit.
- Shutdown waits for connections to drain within the shutdown budget.

## Scope boundaries

The hub moves messages; authorization of who may subscribe is yours (often a
tenant or auth layer). See [Broadcasting](broadcasting.md) for the event side
and [Modules](../concepts/modules.md) for mounting routes.
