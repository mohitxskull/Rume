//! Axum Server-Sent Events (SSE) handler with lag handling and graceful reconnect drain.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::response::Sse;
use axum::response::sse::{Event, KeepAlive};
use futures_util::stream::Stream;
use tokio::sync::broadcast;

use crate::broadcast::presence::{ConnectionKey, PresenceConnections, PresenceReleaseGuard};
use crate::broadcast::registry::{BroadcastAuthContext, ChannelRegistry};
use crate::realtime::auth::{
    RealtimeAuth, SocketId, authorize_room_connection, enforce_cookie_origin, expiry_deadline,
};
use crate::realtime::hub::{
    ConnectionGuard, LagTracker, RealtimeControl, RealtimeError, RealtimeEvent, RealtimeHub,
    RealtimeRecv, RealtimeSubscription,
};

struct SseState {
    sub: RealtimeSubscription,
    _guard: ConnectionGuard,
    _presence_guard: Option<PresenceReleaseGuard>,
    tenant_id: String,
    subject: String,
    room: String,
    socket_id: String,
    control_rx: broadcast::Receiver<RealtimeControl>,
    expiry: Option<tokio::time::Instant>,
    write_timeout: Duration,
    lag_tracker: LagTracker,
    done: bool,
}

enum Next {
    Recv(RealtimeRecv),
    KeepAlive,
    Stop,
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

/// Axum handler streaming tenant-scoped room events over Server-Sent Events.
///
/// When an `Arc<PresenceConnections>` extension is installed, dropping the
/// stream releases the socket's presence memberships through a drop guard. A
/// request without a socket ID is not tracked and relies on heartbeat expiry.
pub async fn sse_handler(
    headers: HeaderMap,
    auth: RealtimeAuth,
    socket_id: SocketId,
    presence: Option<Extension<Arc<PresenceConnections>>>,
    registry: Option<Extension<Arc<ChannelRegistry<BroadcastAuthContext>>>>,
    Path(room): Path<String>,
    Extension(hub): Extension<RealtimeHub>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, RealtimeError> {
    enforce_cookie_origin(&headers, &auth, hub.config().allowed_origins())?;
    authorize_room_connection(
        &auth,
        &room,
        registry
            .as_ref()
            .map(|Extension(registry)| registry.as_ref()),
    )
    .await?;
    let guard = hub.try_track_connection(&auth.tenant_id)?;
    let sub = hub.subscribe(&auth.tenant_id, &room).await?;
    let keepalive_interval = hub.config().heartbeat_interval();
    let socket_id = socket_id.into_socket_id();
    let presence_key = auth
        .socket_id
        .as_deref()
        .map(|socket_id| ConnectionKey::new(&auth.tenant_id, &auth.subject, socket_id));
    let tenant_id = auth.tenant_id;
    let subject = auth.subject.clone();
    let presence_guard = presence.and_then(|Extension(connections)| {
        let key = presence_key?;
        connections.attach(key.clone());
        Some(PresenceReleaseGuard::new(connections, key))
    });

    let state = SseState {
        sub,
        _guard: guard,
        _presence_guard: presence_guard,
        tenant_id,
        subject,
        room,
        socket_id,
        control_rx: hub.subscribe_control(),
        expiry: expiry_deadline(
            auth.expires_at,
            hub.config().max_connection_ttl(),
            hub.clock(),
        ),
        write_timeout: hub.config().sse_write_timeout(),
        lag_tracker: LagTracker::new(hub.config().max_consecutive_lagged()),
        done: false,
    };

    let stream = futures_util::stream::unfold(state, |mut state| async move {
        if state.done {
            return None;
        }
        loop {
            let next = tokio::select! {
                biased;
                _ = sleep_until_opt(state.expiry) => {
                    tracing::debug!(
                        tenant_id = %state.tenant_id,
                        room = %state.room,
                        "closing sse connection: credential expired"
                    );
                    Next::Stop
                }
                signal = state.control_rx.recv() => match signal {
                    Ok(RealtimeControl::DisconnectSubject { tenant_id, subject })
                        if tenant_id == state.tenant_id && subject == state.subject =>
                    {
                        Next::Stop
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => Next::Stop,
                },
                timed = tokio::time::timeout(state.write_timeout, state.sub.recv()) => match timed {
                    Err(_) => Next::KeepAlive,
                    Ok(recv) => Next::Recv(recv),
                },
            };

            let recv = match next {
                Next::Stop => return None,
                Next::KeepAlive => {
                    // Why: bound how long one chunk may wait; a comment event is a
                    // no-op for SSE clients but keeps proxies from idling out.
                    return Some((Ok(Event::default().comment("keep-alive")), state));
                }
                Next::Recv(recv) => recv,
            };

            let evict = state.lag_tracker.record(&recv);
            match recv {
                // Why: `to_others` is delivery-only routing metadata; the
                // excluded tab silently skips the event while every other
                // subscriber still receives it.
                RealtimeRecv::Event(ev) if ev.is_excluded_for(&state.socket_id) => continue,
                RealtimeRecv::Event(ev) => {
                    if let Err(err) = ev.validate() {
                        tracing::warn!(
                            error = %err,
                            tenant_id = %state.tenant_id,
                            room = %state.room,
                            "skipping invalid realtime event on sse"
                        );
                        continue;
                    }
                    let RealtimeEvent {
                        event, data, id, ..
                    } = ev;
                    let mut sse_ev = Event::default().event(event).data(data.to_string());
                    if let Some(id) = id {
                        sse_ev = sse_ev.id(id);
                    }
                    return Some((Ok(sse_ev), state));
                }
                RealtimeRecv::Lagged(skipped) => {
                    tracing::warn!(
                        skipped,
                        tenant_id = %state.tenant_id,
                        room = %state.room,
                        "sse subscriber lagged"
                    );
                    if evict {
                        tracing::warn!(
                            tenant_id = %state.tenant_id,
                            room = %state.room,
                            "evicting sse subscriber after repeated lag"
                        );
                        return None;
                    }
                    let sse_ev = Event::default()
                        .event("lagged")
                        .data(format!(r#"{{"skipped":{skipped}}}"#));
                    return Some((Ok(sse_ev), state));
                }
                RealtimeRecv::Shutdown => {
                    let sse_ev = Event::default()
                        .event("reconnect")
                        .data("server shutting down");
                    state.done = true;
                    return Some((Ok(sse_ev), state));
                }
                RealtimeRecv::Closed => return None,
            }
        }
    });

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(keepalive_interval)))
}
