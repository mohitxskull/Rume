//! Axum Server-Sent Events (SSE) handler with lag handling and graceful reconnect drain.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use axum::response::Sse;
use axum::response::sse::{Event, KeepAlive};
use futures_util::stream::Stream;

use crate::broadcast::presence::{ConnectionKey, PresenceConnections, PresenceReleaseGuard};
use crate::broadcast::registry::{BroadcastAuthContext, ChannelRegistry};
use crate::realtime::auth::{RealtimeAuth, SocketId, authorize_room_connection};
use crate::realtime::hub::{RealtimeError, RealtimeHub, RealtimeRecv};

/// Axum handler streaming tenant-scoped room events over Server-Sent Events.
///
/// When an `Arc<PresenceConnections>` extension is installed, dropping the
/// stream releases the socket's presence memberships through a drop guard. A
/// request without a socket ID is not tracked and relies on heartbeat expiry.
pub async fn sse_handler(
    auth: RealtimeAuth,
    socket_id: SocketId,
    presence: Option<Extension<Arc<PresenceConnections>>>,
    registry: Option<Extension<Arc<ChannelRegistry<BroadcastAuthContext>>>>,
    Path(room): Path<String>,
    Extension(hub): Extension<RealtimeHub>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, RealtimeError> {
    authorize_room_connection(
        &auth,
        &room,
        registry
            .as_ref()
            .map(|Extension(registry)| registry.as_ref()),
    )
    .await?;
    let sub = hub.subscribe(&auth.tenant_id, &room).await?;
    let guard = hub.track_connection();
    let keepalive_interval = hub.config().heartbeat_interval();
    let socket_id = socket_id.into_socket_id();
    let presence_key = auth
        .socket_id
        .as_deref()
        .map(|socket_id| ConnectionKey::new(&auth.tenant_id, &auth.subject, socket_id));
    let tenant_id = auth.tenant_id;
    let presence_guard = presence.and_then(|Extension(connections)| {
        let key = presence_key?;
        connections.attach(key.clone());
        Some(PresenceReleaseGuard::new(connections, key))
    });

    let stream = futures_util::stream::unfold(
        (
            sub,
            guard,
            presence_guard,
            tenant_id,
            room,
            socket_id,
            false,
        ),
        |(mut sub, guard, presence_guard, tenant_id, room, socket_id, done)| async move {
            if done {
                return None;
            }
            loop {
                match sub.recv().await {
                    // Why: `to_others` is delivery-only routing metadata; the
                    // excluded tab silently skips the event while every other
                    // subscriber still receives it.
                    RealtimeRecv::Event(ev) if ev.is_excluded_for(&socket_id) => continue,
                    RealtimeRecv::Event(ev) => {
                        let mut sse_ev = Event::default().event(ev.event).data(ev.data.to_string());
                        if let Some(id) = ev.id {
                            sse_ev = sse_ev.id(id);
                        }
                        return Some((
                            Ok(sse_ev),
                            (
                                sub,
                                guard,
                                presence_guard,
                                tenant_id,
                                room,
                                socket_id,
                                false,
                            ),
                        ));
                    }
                    RealtimeRecv::Lagged(skipped) => {
                        tracing::warn!(
                            skipped,
                            tenant_id = %tenant_id,
                            room = %room,
                            "sse subscriber lagged"
                        );
                        let sse_ev = Event::default()
                            .event("lagged")
                            .data(format!(r#"{{"skipped":{skipped}}}"#));
                        return Some((
                            Ok(sse_ev),
                            (
                                sub,
                                guard,
                                presence_guard,
                                tenant_id,
                                room,
                                socket_id,
                                false,
                            ),
                        ));
                    }
                    RealtimeRecv::Shutdown => {
                        let sse_ev = Event::default()
                            .event("reconnect")
                            .data("server shutting down");
                        return Some((
                            Ok(sse_ev),
                            (sub, guard, presence_guard, tenant_id, room, socket_id, true),
                        ));
                    }
                    RealtimeRecv::Closed => return None,
                }
            }
        },
    );

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(keepalive_interval)))
}
