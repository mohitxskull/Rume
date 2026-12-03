//! Subscription authorization endpoint for private and presence channels.

use axum::extract::Extension;
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::error::BroadcastError;
use crate::broadcast::registry::{ChannelAuthorization, ChannelRegistry, Member};
use crate::realtime::auth::RealtimeAuth;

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
}

/// Authorizes a channel subscription and returns the presence member when applicable.
///
/// Guests are rejected by [`RealtimeAuth`] with `401 Unauthorized`. Invalid
/// channel names produce `400 Bad Request`; denied or unregistered private and
/// presence channels produce `403 Forbidden`.
pub async fn broadcasting_auth_handler<Ctx>(
    Extension(registry): Extension<ChannelRegistry<Ctx>>,
    auth: RealtimeAuth,
    Json(request): Json<BroadcastAuthRequest>,
) -> Result<Json<BroadcastAuthResponse>, BroadcastError>
where
    Ctx: From<RealtimeAuth> + Send + 'static,
{
    let channel = Channel::parse_wire_name(&request.channel_name)?;
    let authorization = registry.authorize(&channel, Ctx::from(auth)).await?;

    let member = match (channel.kind(), authorization) {
        (ChannelKind::Presence, ChannelAuthorization::Presence(member)) => Some(member),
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

    Ok(Json(BroadcastAuthResponse {
        channel_name: channel.wire_name(),
        member,
    }))
}

/// Builds a router mounting [`broadcasting_auth_handler`] at `path`.
///
/// The registry is attached as an axum [`Extension`]; authentication is read
/// from the request by [`RealtimeAuth`] (ticket, [`AuthUser`](rume_security::auth::AuthUser),
/// or session).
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
    }

    fn router_with_user() -> Router {
        broadcasting_auth_router(registry()).layer(Extension(
            AuthUser::new("user-1").with_tenant_id("tenant-a"),
        ))
    }

    async fn post_json(router: Router, uri: &str, body: &str) -> Response {
        router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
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
