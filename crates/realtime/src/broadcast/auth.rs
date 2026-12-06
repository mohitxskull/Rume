//! Subscription authorization endpoint for private and presence channels.

use std::sync::Arc;

use axum::extract::Extension;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::error::BroadcastError;
use crate::broadcast::presence::{
    PresenceConnections, PresenceError, PresenceMembership, PresenceStore,
};
use crate::broadcast::registry::{ChannelAuthorization, ChannelRegistry, Member};
use crate::realtime::auth::{RealtimeAuth, RealtimeTicketSigner};

/// Default path of the broadcasting authorization endpoint.
pub const DEFAULT_BROADCASTING_AUTH_PATH: &str = "/broadcasting/auth";

/// Subscription authorization request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BroadcastAuthRequest {
    /// Wire channel name, e.g. `private-orders.42` or `presence-teams.7`.
    pub channel_name: String,
}

/// Subscription authorization response body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BroadcastAuthResponse {
    /// Canonical wire channel name that was authorized.
    pub channel_name: String,
    /// Presence member, returned only for authorized presence subscriptions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<Member>,
    /// Server-issued socket ID bound into `ticket`, when a signer is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_id: Option<String>,
    /// Short-lived, room-scoped realtime ticket for the WebSocket/SSE upgrade.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
}

/// Lifetime of a room-scoped ticket minted by the authorization endpoint.
const BROADCAST_TICKET_TTL_SECS: u64 = 300;

/// Authorizes a channel subscription and returns the presence member when applicable.
///
/// When a [`PresenceStore`] is attached as an axum `Extension`, an authorized
/// presence member is joined before the response is returned. When an
/// `Arc<PresenceConnections>` extension is also present and the request carries
/// a validated `SocketId`, the socket is recorded as owning that membership so
/// the WebSocket/SSE transport can leave presence on disconnect. Requests
/// without a socket ID are not tracked and rely on heartbeat expiry. Guests are
/// rejected by [`RealtimeAuth`] with `401 Unauthorized`. Invalid channel names
/// produce `400 Bad Request`; denied or unregistered private and presence
/// channels produce `403 Forbidden`.
pub async fn broadcasting_auth_handler<Ctx>(
    Extension(registry): Extension<ChannelRegistry<Ctx>>,
    presence: Option<Extension<Arc<dyn PresenceStore>>>,
    presence_connections: Option<Extension<Arc<PresenceConnections>>>,
    signer: Option<Extension<RealtimeTicketSigner>>,
    auth: RealtimeAuth,
    Json(request): Json<BroadcastAuthRequest>,
) -> Result<Json<BroadcastAuthResponse>, BroadcastError>
where
    Ctx: From<RealtimeAuth> + Send + 'static,
{
    let channel = Channel::parse_wire_name(&request.channel_name)?;
    let tenant_id = auth.tenant_id.clone();
    let subject = auth.subject.clone();
    // Why: the socket ID is generated here, never accepted from the client, so
    // presence ownership cannot be claimed by guessing another tab's ID.
    let signer = signer.map(|Extension(signer)| signer);
    let server_socket_id = signer
        .is_some()
        .then(|| rume_foundation::id::uuid_v4().to_string());
    let authorization = registry.authorize(&channel, Ctx::from(auth)).await?;

    let member = match (channel.kind(), authorization) {
        (ChannelKind::Presence, ChannelAuthorization::Presence(member)) => {
            if member.id != subject {
                // Why: the presence member is keyed by the authenticated subject
                // so a disconnect can never leave (or evict) another identity.
                tracing::warn!(
                    channel_kind = %channel.kind(),
                    "presence authorization member id does not match the authenticated subject; denying"
                );
                return Err(BroadcastError::Denied);
            }
            let wire_name = channel.wire_name();
            if let Some(Extension(store)) = presence {
                store
                    .join(&tenant_id, &wire_name, member.clone())
                    .await
                    .map_err(|err| presence_auth_error(err, &channel))?;
            }
            if let (Some(Extension(connections)), Some(socket_id)) =
                (presence_connections, server_socket_id.as_deref())
            {
                connections.register(
                    socket_id,
                    PresenceMembership::new(&tenant_id, &wire_name, &subject),
                );
            }
            Some(member)
        }
        (ChannelKind::Presence, ChannelAuthorization::Allowed) => {
            // Why: a presence subscription without an explicit member cannot be
            // tracked or safely broadcast; fail closed.
            tracing::warn!(
                channel = %channel.wire_name(),
                "presence authorization callback returned Allowed without a member; denying"
            );
            return Err(BroadcastError::Denied);
        }
        (_, ChannelAuthorization::Denied) => return Err(BroadcastError::Denied),
        (_, _) => None,
    };

    let wire_name = channel.wire_name();
    let ticket = match (signer, server_socket_id.as_deref()) {
        (Some(signer), Some(socket_id)) => Some(
            signer
                .issue_with_socket_id(
                    subject,
                    tenant_id,
                    Some(wire_name.clone()),
                    Some(socket_id.to_string()),
                    BROADCAST_TICKET_TTL_SECS,
                )
                .map_err(|_| BroadcastError::Denied)?,
        ),
        _ => None,
    };

    Ok(Json(BroadcastAuthResponse {
        channel_name: wire_name,
        member,
        socket_id: server_socket_id,
        ticket,
    }))
}

fn presence_auth_error(err: PresenceError, channel: &Channel) -> BroadcastError {
    tracing::error!(
        error = %err,
        channel_kind = %channel.kind(),
        "presence authorization join failed"
    );
    match err {
        PresenceError::InvalidTenant => BroadcastError::InvalidTenant,
        PresenceError::InvalidChannel => BroadcastError::Denied,
        PresenceError::NotJoined | PresenceError::Unavailable => BroadcastError::Unavailable,
        PresenceError::Backend => BroadcastError::Delivery,
    }
}

/// Removes `member_id` from a presence channel after a client disconnects.
///
/// This is the low-level escape hatch: transports that install
/// [`PresenceConnections`] release their memberships automatically on
/// disconnect and only call this when the last socket for a membership closes.
/// A member that is never explicitly removed still disappears when its
/// heartbeat TTL expires. The channel name is parsed and validated exactly like
/// a [`BroadcastAuthRequest`].
pub async fn leave_presence(
    store: &dyn PresenceStore,
    tenant_id: &str,
    channel_name: &str,
    member_id: &str,
) -> Result<(), PresenceError> {
    let channel = Channel::parse_wire_name(channel_name).map_err(|err| {
        tracing::debug!(error = %err, "invalid presence channel name");
        PresenceError::InvalidChannel
    })?;
    if channel.kind() != ChannelKind::Presence {
        return Err(PresenceError::InvalidChannel);
    }
    store
        .leave(tenant_id, &channel.wire_name(), member_id)
        .await
}

/// Builds a router mounting [`broadcasting_auth_handler`] at `path`.
///
/// The registry is attached as an axum [`Extension`]; authentication is read
/// from the request by [`RealtimeAuth`] (ticket, [`AuthUser`](rume_security::auth::AuthUser),
/// or session). Attach an `Arc<dyn PresenceStore>` extension to track presence
/// joins. Attach an `Arc<PresenceConnections>` extension (and register its
/// [`PresenceCleanupService`](crate::broadcast::presence::PresenceCleanupService)
/// with the application runtime) to leave presence when the owning WebSocket or
/// SSE connection disconnects; without it, heartbeat expiry covers cleanup.
pub fn broadcasting_auth_route<Ctx>(path: impl AsRef<str>, registry: ChannelRegistry<Ctx>) -> Router
where
    Ctx: From<RealtimeAuth> + Send + Sync + 'static,
{
    let path = path.as_ref().to_string();
    Router::new()
        .route(&path, post(broadcasting_auth_handler::<Ctx>))
        .layer(Extension(registry))
}

/// Builds a router mounting the authorization endpoint at [`DEFAULT_BROADCASTING_AUTH_PATH`].
pub fn broadcasting_auth_router<Ctx>(registry: ChannelRegistry<Ctx>) -> Router
where
    Ctx: From<RealtimeAuth> + Send + Sync + 'static,
{
    broadcasting_auth_route(DEFAULT_BROADCASTING_AUTH_PATH, registry)
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use axum::response::Response;
    use rume_security::auth::AuthUser;
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;
    use crate::broadcast::presence::InMemoryPresenceStore;
    use crate::broadcast::registry::BroadcastAuthContext;

    fn registry() -> ChannelRegistry<BroadcastAuthContext> {
        ChannelRegistry::new()
            .private(
                "orders.{order}",
                |params, ctx: BroadcastAuthContext| async move {
                    if params.get("order") == Some("42") && ctx.tenant_id == "tenant-a" {
                        ChannelAuthorization::Allowed
                    } else {
                        ChannelAuthorization::Denied
                    }
                },
            )
            .expect("private pattern")
            .presence(
                "teams.{team}",
                |params, ctx: BroadcastAuthContext| async move {
                    if params.get("team") == Some("7") {
                        ChannelAuthorization::Presence(Member::new(
                            ctx.subject,
                            json!({ "team": 7 }),
                        ))
                    } else {
                        ChannelAuthorization::Denied
                    }
                },
            )
            .expect("presence pattern")
    }

    fn router_with_user() -> Router {
        broadcasting_auth_router(registry()).layer(Extension(
            AuthUser::new("user-1").with_tenant_id("tenant-a"),
        ))
    }

    fn router_with_presence(store: Arc<dyn PresenceStore>) -> Router {
        router_with_user().layer(Extension(store))
    }

    fn test_signer() -> RealtimeTicketSigner {
        RealtimeTicketSigner::new(b"0123456789abcdef0123456789abcdef").expect("signer")
    }

    fn router_with_presence_and_connections(
        store: Arc<dyn PresenceStore>,
        connections: Arc<PresenceConnections>,
    ) -> Router {
        router_with_presence(store)
            .layer(Extension(connections))
            .layer(Extension(test_signer()))
    }

    async fn post_json(router: Router, uri: &str, body: &str) -> Response {
        post_json_with_socket(router, uri, body, None).await
    }

    async fn post_json_with_socket(
        router: Router,
        uri: &str,
        body: &str,
        socket_id: Option<&str>,
    ) -> Response {
        let mut request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(socket_id) = socket_id {
            request = request.header(crate::realtime::auth::SOCKET_ID_HEADER, socket_id);
        }
        router
            .oneshot(request.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response")
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    #[tokio::test]
    async fn authorizes_registered_private_channel() {
        let response = post_json(
            router_with_user(),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"private-orders.42"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["channel_name"], "private-orders.42");
        assert!(body.get("member").is_none());
    }

    #[tokio::test]
    async fn returns_member_json_for_presence_channel() {
        let response = post_json(
            router_with_user(),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.7"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["channel_name"], "presence-teams.7");
        assert_eq!(body["member"]["id"], "user-1");
        assert_eq!(body["member"]["info"]["team"], 7);
    }

    #[tokio::test]
    async fn authorized_presence_joins_the_member_in_the_store() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let response = post_json(
            router_with_presence(store.clone()),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.7"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            store
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-1", json!({ "team": 7 }))]
        );
    }

    #[tokio::test]
    async fn authorized_presence_registers_the_socket_connection() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let (connections, _receiver) = PresenceConnections::new(8);
        let response = post_json_with_socket(
            router_with_presence_and_connections(store, Arc::clone(&connections)),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.7"}"#,
            Some("tab-a"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        let server_socket = body["socket_id"].as_str().expect("server socket id");
        assert_ne!(
            server_socket, "tab-a",
            "client-supplied socket ids must never own presence"
        );
        let ticket = test_signer()
            .verify(body["ticket"].as_str().expect("ticket"))
            .expect("verify ticket");
        assert_eq!(ticket.socket_id.as_deref(), Some(server_socket));
        assert_eq!(ticket.room.as_deref(), Some("presence-teams.7"));
        assert_eq!(
            connections.connection_count(&PresenceMembership::new(
                "tenant-a",
                "presence-teams.7",
                "user-1",
            )),
            1
        );
    }

    #[tokio::test]
    async fn missing_client_socket_id_still_gets_a_server_issued_socket() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let (connections, _receiver) = PresenceConnections::new(8);
        let response = post_json(
            router_with_presence_and_connections(store.clone(), Arc::clone(&connections)),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.7"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert!(
            body["socket_id"].is_string(),
            "the server always issues the socket id"
        );
        assert!(
            body["ticket"].is_string(),
            "the socket id is bound into a signed ticket"
        );
        assert_eq!(
            connections.tracked_memberships(),
            1,
            "the server-issued socket owns the presence membership"
        );
        assert_eq!(
            store
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("members")
                .len(),
            1,
            "the member is still joined even when the connection cannot be tracked"
        );
    }

    #[tokio::test]
    async fn denied_presence_is_not_registered() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let (connections, _receiver) = PresenceConnections::new(8);
        let response = post_json_with_socket(
            router_with_presence_and_connections(store, Arc::clone(&connections)),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.9"}"#,
            Some("tab-a"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(connections.tracked_memberships(), 0);
        assert_eq!(connections.tracked_sockets(), 0);
    }

    #[tokio::test]
    async fn presence_member_id_must_match_the_authenticated_subject() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let (connections, _receiver) = PresenceConnections::new(8);
        let registry: ChannelRegistry<BroadcastAuthContext> = ChannelRegistry::new()
            .presence("teams.{team}", |_, _| async {
                ChannelAuthorization::Presence(Member::new("someone-else", json!({})))
            })
            .expect("presence pattern");
        let router = broadcasting_auth_router(registry)
            .layer(Extension(
                AuthUser::new("user-1").with_tenant_id("tenant-a"),
            ))
            .layer(Extension(store.clone() as Arc<dyn PresenceStore>))
            .layer(Extension(Arc::clone(&connections)));

        let response = post_json_with_socket(
            router,
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.7"}"#,
            Some("tab-a"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(connections.tracked_memberships(), 0);
        assert!(
            store
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("members")
                .is_empty(),
            "a mismatched member must not be joined"
        );
    }

    #[tokio::test]
    async fn denied_presence_is_not_joined() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let response = post_json(
            router_with_presence(store.clone()),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"presence-teams.9"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            store
                .members("tenant-a", "presence-teams.9")
                .await
                .expect("members")
                .is_empty(),
            "a denied presence subscription must never be tracked"
        );
    }

    #[tokio::test]
    async fn private_channels_are_not_joined_as_presence() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let response = post_json(
            router_with_presence(store.clone()),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"private-orders.42"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            store
                .members("tenant-a", "presence-orders.42")
                .await
                .expect("members")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn presence_members_are_scoped_by_tenant() {
        let store = Arc::new(InMemoryPresenceStore::default());
        let registry = registry();
        let tenant_a = broadcasting_auth_router(registry.clone())
            .layer(Extension(
                AuthUser::new("user-1").with_tenant_id("tenant-a"),
            ))
            .layer(Extension(store.clone() as Arc<dyn PresenceStore>));
        let tenant_b = broadcasting_auth_router(registry)
            .layer(Extension(
                AuthUser::new("user-2").with_tenant_id("tenant-b"),
            ))
            .layer(Extension(store.clone() as Arc<dyn PresenceStore>));

        for router in [tenant_a, tenant_b] {
            let response = post_json(
                router,
                DEFAULT_BROADCASTING_AUTH_PATH,
                r#"{"channel_name":"presence-teams.7"}"#,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }

        assert_eq!(
            store
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("tenant a"),
            vec![Member::new("user-1", json!({ "team": 7 }))]
        );
        assert_eq!(
            store
                .members("tenant-b", "presence-teams.7")
                .await
                .expect("tenant b"),
            vec![Member::new("user-2", json!({ "team": 7 }))]
        );
    }

    #[tokio::test]
    async fn leave_presence_removes_members_and_validates_the_channel() {
        let store = InMemoryPresenceStore::default();
        store
            .join(
                "tenant-a",
                "presence-teams.7",
                Member::new("user-1", json!({})),
            )
            .await
            .expect("join");

        leave_presence(&store, "tenant-a", "presence-teams.7", "user-1")
            .await
            .expect("leave");
        assert!(
            store
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("members")
                .is_empty()
        );
        assert_eq!(
            leave_presence(&store, "tenant-a", "private-teams.7", "user-1").await,
            Err(PresenceError::InvalidChannel)
        );
        assert_eq!(
            leave_presence(&store, "tenant-a", "bad:name", "user-1").await,
            Err(PresenceError::InvalidChannel)
        );
    }

    #[tokio::test]
    async fn allows_public_channels_without_registration() {
        let response = post_json(
            router_with_user(),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"lobby"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["channel_name"], "lobby");
    }

    #[tokio::test]
    async fn denies_unregistered_and_unauthorized_channels() {
        for channel in ["private-exports.1", "private-orders.7", "presence-teams.9"] {
            let response = post_json(
                router_with_user(),
                DEFAULT_BROADCASTING_AUTH_PATH,
                &format!(r#"{{"channel_name":"{channel}"}}"#),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "channel {channel} must be denied"
            );
        }
    }

    #[tokio::test]
    async fn rejects_invalid_channel_names() {
        let response = post_json(
            router_with_user(),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"private-bad:name"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn rejects_guests() {
        let response = post_json(
            broadcasting_auth_router(registry()),
            DEFAULT_BROADCASTING_AUTH_PATH,
            r#"{"channel_name":"private-orders.42"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn path_is_configurable() {
        let router = broadcasting_auth_route("/custom/broadcast/auth", registry()).layer(
            Extension(AuthUser::new("user-1").with_tenant_id("tenant-a")),
        );
        let response = post_json(
            router,
            "/custom/broadcast/auth",
            r#"{"channel_name":"private-orders.42"}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}
