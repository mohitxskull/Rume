//! Typed broadcasting errors and their HTTP representation.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rume_foundation::error::AppError;
use thiserror::Error;

use crate::broadcast::channel::{ChannelKind, ChannelNameError};

/// Errors returned by broadcasting dispatch, authorization, and delivery.
///
/// Broker and transport failures are collapsed into [`BroadcastError::Delivery`]
/// and [`BroadcastError::Unavailable`]; the raw error is logged server-side and
/// never carried in this type, so it cannot leak through `Debug`, `Display`, or
/// an HTTP response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BroadcastError {
    /// A channel name failed centralized validation.
    #[error("invalid {kind} channel: {reason}")]
    InvalidChannel {
        /// Kind of the offending channel.
        kind: ChannelKind,
        /// Validation failure reason.
        reason: ChannelNameError,
    },
    /// A registered channel pattern is malformed.
    #[error("invalid channel pattern: {reason}")]
    InvalidPattern {
        /// Static description of the pattern problem.
        reason: &'static str,
    },
    /// The tenant identifier is empty or contains reserved characters.
    #[error("invalid tenant identifier")]
    InvalidTenant,
    /// The subscription is not authorized (including unregistered channels).
    #[error("broadcast subscription denied")]
    Denied,
    /// Broadcasting is temporarily unavailable (for example during shutdown).
    #[error("broadcasting is temporarily unavailable")]
    Unavailable,
    /// No broadcast job queue is configured on the dispatcher.
    #[error("broadcast queue is not configured")]
    QueueUnavailable,
    /// The event payload could not be serialized.
    #[error("broadcast payload could not be serialized")]
    Payload,
    /// Delivery to the hub or its backplane failed.
    #[error("broadcast delivery failed")]
    Delivery,
}

impl IntoResponse for BroadcastError {
    fn into_response(self) -> Response {
        match self {
            // Why: the validation message contains only the static reason, never the
            // client-supplied channel name, so it is safe to echo as Problem Details.
            Self::InvalidChannel { .. } => AppError::bad_request(self.to_string()).into_response(),
            Self::InvalidTenant => {
                AppError::bad_request("invalid tenant identifier").into_response()
            }
            Self::InvalidPattern { .. } | Self::Payload | Self::Delivery => {
                AppError::internal("broadcast failed").into_response()
            }
            Self::Denied => AppError::Forbidden.into_response(),
            Self::Unavailable | Self::QueueUnavailable => AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "BROADCAST_UNAVAILABLE",
                message: "broadcasting is temporarily unavailable".to_string(),
            }
            .into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::header::CONTENT_TYPE;

    use super::*;

    #[tokio::test]
    async fn delivery_errors_render_as_opaque_internal_errors() {
        let response = BroadcastError::Delivery.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("read body");
        let body = String::from_utf8_lossy(&body);
        assert!(
            !body.contains("pubsub") && !body.contains("redis"),
            "internal broadcast errors must not leak transport details: {body}"
        );
    }

    #[tokio::test]
    async fn denied_renders_forbidden_problem_details() {
        let response = BroadcastError::Denied.into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/problem+json")
        );
    }

    #[tokio::test]
    async fn invalid_channel_renders_bad_request_without_echoing_the_name() {
        let response = BroadcastError::InvalidChannel {
            kind: ChannelKind::Private,
            reason: ChannelNameError::ReservedSeparator,
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("read body");
        let body = String::from_utf8_lossy(&body);
        assert!(
            !body.contains("bad:name"),
            "the raw channel name must never be echoed: {body}"
        );
    }
}
