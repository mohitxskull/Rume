//! Axum WebSocket upgrade handler with ping/pong heartbeats and graceful drain.

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{Path, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::Response;

use crate::broadcast::presence::{ConnectionKey, PresenceConnections, PresenceReleaseGuard};
use crate::broadcast::registry::{BroadcastAuthContext, ChannelRegistry};
use crate::realtime::auth::{
    RealtimeAuth, SocketId, authorize_room_connection, enforce_cookie_origin, expiry_deadline,
};
use crate::realtime::hub::{
    ConnectionGuard, LagTracker, RealtimeControl, RealtimeError, RealtimeHub, RealtimeRecv,
    RealtimeSubscription,
};

/// Axum handler upgrading a request to a tenant-scoped WebSocket room stream.
///
/// When an `Arc<PresenceConnections>` extension is installed, the socket's
/// presence memberships are released when the WebSocket ends. A request without
/// a socket ID is not tracked and relies on presence heartbeat expiry.
// Why: an axum handler's parameters are extractors, not a callable API; grouping
// them into a struct would hide which extractors run in which order.
#[allow(clippy::too_many_arguments)]
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    auth: RealtimeAuth,
    socket_id: SocketId,
    presence: Option<Extension<Arc<PresenceConnections>>>,
    registry: Option<Extension<Arc<ChannelRegistry<BroadcastAuthContext>>>>,
    Path(room): Path<String>,
    Extension(hub): Extension<RealtimeHub>,
) -> Result<Response, RealtimeError> {
    enforce_cookie_origin(&headers, &auth, hub.config().allowed_origins())?;
    authorize_room_connection(
        &auth,
        &room,
        registry
            .as_ref()
            .map(|Extension(registry)| registry.as_ref()),
    )
    .await?;
    let connection_guard = hub.try_track_connection(&auth.tenant_id)?;
    let sub = hub.subscribe(&auth.tenant_id, &room).await?;
    // Why: track before upgrading so an over-capacity request is rejected with a
    // plain HTTP error instead of a 101 that is immediately closed.
    let expiry = expiry_deadline(
        auth.expires_at,
        hub.config().max_connection_ttl(),
        hub.clock(),
    );
    let max_message_size = hub.config().max_message_size();
    let max_frame_size = hub.config().max_frame_size();
    let max_write_buffer_size = hub.config().max_write_buffer_size();
    let presence = presence.map(|Extension(connections)| connections);
    // Why: only a server-issued, signed socket ID may own presence. The raw
    // query/header socket ID below stays delivery-exclusion metadata.
    let presence_key = auth
        .socket_id
        .as_deref()
        .map(|socket_id| ConnectionKey::new(&auth.tenant_id, &auth.subject, socket_id));

    // Why: tungstenite asserts `max_write_buffer_size > write_buffer_size`; the
    // upgrade's default write buffer is 128 KiB, so always derive a smaller
    // write buffer from the configured cap instead of relying on that default.
    let write_buffer_size = (max_write_buffer_size / 2).max(1);
    Ok(ws
        .max_message_size(max_message_size)
        .max_frame_size(max_frame_size)
        .write_buffer_size(write_buffer_size)
        .max_write_buffer_size(max_write_buffer_size)
        .on_upgrade(move |socket| {
            handle_ws_socket(
                socket,
                hub,
                sub,
                auth,
                room,
                socket_id.into_socket_id(),
                presence,
                presence_key,
                connection_guard,
                expiry,
            )
        }))
}

async fn send_with_timeout(socket: &mut WebSocket, msg: Message, timeout: Duration) -> bool {
    // Why: A client with a zero TCP receive window would otherwise stall `socket.send().await`
    // indefinitely, preventing heartbeat enforcement and `RealtimeRecv::Shutdown` from running.
    matches!(
        tokio::time::timeout(timeout, socket.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_socket(
    mut socket: WebSocket,
    hub: RealtimeHub,
    mut sub: RealtimeSubscription,
    auth: RealtimeAuth,
    room: String,
    socket_id: String,
    presence: Option<Arc<PresenceConnections>>,
    presence_key: Option<ConnectionKey>,
    _connection_guard: ConnectionGuard,
    expiry: Option<tokio::time::Instant>,
) {
    // Why: release on drop, not at the end of the loop. An aborted or panicked
    // WS task would otherwise leak an attached socket that `reap()` exempts
    // from both TTL and capacity eviction forever.
    let _presence_guard = presence.as_ref().and_then(|connections| {
        let key = presence_key?;
        connections.attach(key.clone());
        Some(PresenceReleaseGuard::new(Arc::clone(connections), key))
    });
    let hb_interval = hub.config().heartbeat_interval();
    let hb_timeout = hub.config().heartbeat_timeout();
    let max_pings = hub.config().max_client_pings_per_interval();
    let mut control_rx = hub.subscribe_control();
    let mut lag_tracker = LagTracker::new(hub.config().max_consecutive_lagged());

    let mut ping_ticker = tokio::time::interval(hb_interval);
    ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so we wait one full interval before the first Ping.
    ping_ticker.tick().await;

    let mut awaiting_pong_since: Option<tokio::time::Instant> = None;
    let mut ping_window_start = tokio::time::Instant::now();
    let mut pings_in_window = 0u32;

    loop {
        // Why: an overflowing (absurdly large) timeout means "no deadline", not a panic.
        let pong_deadline = awaiting_pong_since.and_then(|t| t.checked_add(hb_timeout));

        // Why: fair (unbiased) `select!` ensures continuous outbound broadcasts on `sub.recv()`
        // cannot starve incoming `Pong` frames on `socket.recv()` and trigger false heartbeat timeouts.
        tokio::select! {
            recv = sub.recv() => {
                let evict = lag_tracker.record(&recv);
                match recv {
                    RealtimeRecv::Event(ev) => {
                        if ev.is_excluded_for(&socket_id) {
                            continue;
                        }
                        match serde_json::to_string(&ev) {
                            Ok(json) => {
                                if !send_with_timeout(&mut socket, Message::Text(json.into()), hb_timeout).await {
                                    break;
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, "failed to serialize realtime ws event");
                            }
                        }
                    }
                    RealtimeRecv::Lagged(skipped) => {
                        tracing::warn!(
                            skipped,
                            tenant_id = %auth.tenant_id,
                            room = %room,
                            "websocket subscriber lagged"
                        );
                        if evict {
                            tracing::warn!(
                                tenant_id = %auth.tenant_id,
                                room = %room,
                                "evicting websocket subscriber after repeated lag"
                            );
                            let _ = send_with_timeout(
                                &mut socket,
                                Message::Close(Some(CloseFrame {
                                    code: 1013,
                                    reason: "subscriber lagged".into(),
                                })),
                                hb_timeout,
                            )
                            .await;
                            break;
                        }
                        let lag_json = serde_json::json!({
                            "event": "lagged",
                            "data": { "skipped": skipped }
                        })
                        .to_string();
                        if !send_with_timeout(&mut socket, Message::Text(lag_json.into()), hb_timeout).await {
                            break;
                        }
                    }
                    RealtimeRecv::Shutdown => {
                        let _ = send_with_timeout(
                            &mut socket,
                            Message::Close(Some(CloseFrame {
                                code: 1001,
                                reason: "server shutting down".into(),
                            })),
                            hb_timeout,
                        )
                        .await;
                        break;
                    }
                    RealtimeRecv::Closed => break,
                }
            },
            signal = control_rx.recv() => match signal {
                Ok(RealtimeControl::DisconnectSubject { tenant_id, subject })
                    if tenant_id == auth.tenant_id && subject == auth.subject =>
                {
                    let _ = send_with_timeout(
                        &mut socket,
                        Message::Close(Some(CloseFrame {
                            code: 1008,
                            reason: "connection revoked".into(),
                        })),
                        hb_timeout,
                    )
                    .await;
                    break;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            _ = sleep_until_opt(expiry) => {
                let _ = send_with_timeout(
                    &mut socket,
                    Message::Close(Some(CloseFrame {
                        code: 1008,
                        reason: "ticket expired".into(),
                    })),
                    hb_timeout,
                )
                .await;
                break;
            },
            _ = async {
                match pong_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                tracing::warn!(
                    tenant_id = %auth.tenant_id,
                    room = %room,
                    "websocket heartbeat timeout; closing unresponsive client"
                );
                let _ = send_with_timeout(
                    &mut socket,
                    Message::Close(Some(CloseFrame {
                        code: 1001,
                        reason: "heartbeat timeout".into(),
                    })),
                    hb_timeout,
                )
                .await;
                break;
            },
            _ = ping_ticker.tick() => {
                if awaiting_pong_since.is_none() {
                    if !send_with_timeout(&mut socket, Message::Ping(Bytes::new()), hb_timeout).await {
                        break;
                    }
                    awaiting_pong_since = Some(tokio::time::Instant::now());
                }
            },
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Pong(_))) => {
                    awaiting_pong_since = None;
                }
                Some(Ok(Message::Ping(payload))) => {
                    let now = tokio::time::Instant::now();
                    if now.duration_since(ping_window_start) >= hb_interval {
                        ping_window_start = now;
                        pings_in_window = 0;
                    }
                    pings_in_window = pings_in_window.saturating_add(1);
                    if pings_in_window > max_pings {
                        tracing::warn!(
                            tenant_id = %auth.tenant_id,
                            room = %room,
                            "client ping rate limit exceeded; closing"
                        );
                        let _ = send_with_timeout(
                            &mut socket,
                            Message::Close(Some(CloseFrame {
                                code: 1008,
                                reason: "ping rate limit exceeded".into(),
                            })),
                            hb_timeout,
                        )
                        .await;
                        break;
                    }
                    if !send_with_timeout(&mut socket, Message::Pong(payload), hb_timeout).await {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            }
        }
    }
}
