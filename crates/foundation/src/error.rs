//! Application error type and HTTP response mapping.
//!
//! Errors are split into two concerns:
//! - client-visible, developer-intentional errors ([`AppError::Public`] and
//!   the safe generic variants), rendered to the client as-is;
//! - internal diagnostic errors ([`AppError::Internal`]), whose source is
//!   logged server-side while clients receive a generic message.
//!
//! All responses use the RFC 9457 Problem Details format
//! (<https://www.rfc-editor.org/rfc/rfc9457>).

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use thiserror::Error;
use tracing::{error, warn};

/// The RFC 9457 problem type URI.
const PROBLEM_TYPE_URI: &str = "about:blank";

/// The RFC 9457 media type for Problem Details responses.
const PROBLEM_JSON_MEDIA_TYPE: &str = "application/problem+json";

/// Build an RFC 9457 Problem Details response with the correct media type.
fn problem_details_response(status: StatusCode, details: &ProblemDetails) -> Response {
    let body = serde_json::to_string(details).unwrap_or_else(|_| {
        serde_json::json!({
            "type": PROBLEM_TYPE_URI,
            "title": "Error",
            "status": status.as_u16(),
            "detail": "An error occurred.",
            "code": "ERROR",
        })
        .to_string()
    });

    let builder = Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, PROBLEM_JSON_MEDIA_TYPE);
    builder.body(Body::from(body)).unwrap()
}

/// A single validation error detail, with the field path and message.
#[derive(Debug, Serialize)]
pub struct ValidationErrorDetail {
    /// Field path that failed validation.
    pub field: String,
    /// Human-readable validation message.
    pub message: String,
}

/// RFC 9457 Problem Details response body.
///
/// `details` is a Rume extension carrying structured validation errors; it
/// is omitted entirely when absent. `instance` and `request_id` serialize
/// as `null` when absent, matching the RFC's optional treatment.
#[derive(Serialize)]
struct ProblemDetails {
    r#type: String,
    title: String,
    status: u16,
    detail: String,
    instance: Option<String>,
    code: String,
    request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Vec<ValidationErrorDetail>>,
}

/// The diagnostic source of an [`AppError::Internal`], kept as a string.
///
/// Wrapped in a newtype so thiserror treats it as the chained error
/// source (`String` itself does not implement `std::error::Error`). The
/// source is logged server-side via tracing with captured backtrace and active span.
#[derive(Debug)]
pub struct InternalSource {
    /// Diagnostic message (never sent to clients).
    pub message: String,
    /// Captured backtrace, when available.
    pub backtrace: Option<std::backtrace::Backtrace>,
    /// Tracing span context captured at construction.
    pub span_context: Option<String>,
}

impl InternalSource {
    /// Creates a new internal diagnostic error source with backtrace and span context.
    pub fn new(source: impl Into<String>) -> Self {
        let span = tracing::Span::current();
        // Why: `Id`'s Debug is `Some(Id(1))`, which is not a stable identifier
        // across runs or processes. Use the span's u64 id instead so the
        // recorded span context is stable and parseable.
        let span_context = span.id().map(|id| format!("/spans/{}", id.into_u64()));
        Self {
            message: source.into(),
            backtrace: Some(std::backtrace::Backtrace::capture()),
            span_context,
        }
    }

    /// Attaches an explicit backtrace.
    pub fn with_backtrace(mut self, backtrace: std::backtrace::Backtrace) -> Self {
        self.backtrace = Some(backtrace);
        self
    }

    /// Attaches an explicit span context.
    pub fn with_span_context(mut self, span_context: impl Into<String>) -> Self {
        self.span_context = Some(span_context.into());
        self
    }
}

impl From<String> for InternalSource {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl From<&str> for InternalSource {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl std::fmt::Display for InternalSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for InternalSource {}

/// Errors that can be returned from a Rume handler.
///
/// ```
/// use rume_foundation::error::AppError;
///
/// let missing = AppError::not_found("post missing");
/// let conflict = AppError::conflict("already exists");
/// let internal = AppError::internal("database unavailable");
///
/// assert_eq!(missing.status_code(), axum::http::StatusCode::NOT_FOUND);
/// assert_eq!(conflict.status_code(), axum::http::StatusCode::CONFLICT);
/// assert_eq!(internal.status_code(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
/// ```
#[derive(Debug, Error)]
pub enum AppError {
    /// The requested resource does not exist.
    #[error("not found")]
    NotFound,

    /// The requested resource does not exist, with a detail message.
    #[error("not found: {message}")]
    NotFoundWithDetail {
        /// Detail message.
        message: String,
    },

    /// The request was malformed.
    #[error("bad request: {message}")]
    BadRequest {
        /// Stable machine-readable error code.
        code: &'static str,
        /// Detail message.
        message: String,
    },

    /// The request is not authenticated.
    #[error("unauthorized")]
    Unauthorized,

    /// The authenticated caller is not allowed to perform the request.
    #[error("forbidden")]
    Forbidden,

    /// The request payload failed validation.
    #[error("validation failed")]
    Validation {
        /// Per-field validation errors.
        details: Vec<ValidationErrorDetail>,
    },

    /// The request conflicts with the current state.
    #[error("conflict: {message}")]
    Conflict {
        /// Stable machine-readable error code.
        code: &'static str,
        /// Detail message.
        message: String,
    },

    /// An internal error occurred; details are logged, never returned.
    #[error("internal server error")]
    Internal {
        /// Diagnostic source, logged server-side.
        source: InternalSource,
        /// Request identifier, when known.
        request_id: Option<String>,
    },

    /// A public error with an explicit status and message.
    #[error("{message}")]
    Public {
        /// HTTP status to return.
        status: StatusCode,
        /// Stable machine-readable error code.
        code: &'static str,
        /// Client-visible message.
        message: String,
    },
}

impl AppError {
    /// Creates an internal server error from a diagnostic message.
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal {
            source: InternalSource::new(msg),
            request_id: None,
        }
    }

    /// Creates a 400 Bad Request error with a custom message.
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::BadRequest {
            code: "BAD_REQUEST",
            message: msg.into(),
        }
    }

    /// Creates a 404 Not Found error with a diagnostic message (redacted in production,
    /// matching [`Self::bad_request`] and [`Self::conflict`]; use [`Self::Public`] for
    /// explicitly client-facing 404 messages) (`RC-42`).
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFoundWithDetail {
            message: msg.into(),
        }
    }

    /// Creates a 409 Conflict error with a custom message.
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict {
            code: "CONFLICT",
            message: msg.into(),
        }
    }

    /// The HTTP status code for this error.
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::NotFound | Self::NotFoundWithDetail { .. } => StatusCode::NOT_FOUND,
            Self::BadRequest { .. } => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Validation { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Conflict { .. } => StatusCode::CONFLICT,
            Self::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Public { status, .. } => *status,
        }
    }
}

/// A Problem Details body with the standard fields filled in.
///
/// `title` and `detail` are static because they describe the *class* of
/// error, not the triggering request; the raw request-specific detail is
/// never echoed here — that is the job of [`AppError::Public`] (which
/// passes a developer-intentional message) or the server-side logs.
fn problem(
    status: StatusCode,
    title: &'static str,
    detail: impl Into<String>,
    code: &'static str,
    request_id: Option<String>,
    details: Option<Vec<ValidationErrorDetail>>,
) -> ProblemDetails {
    ProblemDetails {
        r#type: "about:blank".to_string(),
        title: title.to_string(),
        status: status.as_u16(),
        detail: detail.into(),
        instance: None,
        code: code.to_string(),
        request_id,
        details,
    }
}

/// Human-readable title for a status code, used by [`AppError::Public`].
///
/// 422 renders as "Validation Failed" rather than the canonical
/// "Unprocessable Entity", since validation failures are reported to the
/// client in that form. Non-standard codes without a canonical reason fall
/// back to "Error".
fn title_for(status: StatusCode) -> &'static str {
    if status == StatusCode::UNPROCESSABLE_ENTITY {
        return "Validation Failed";
    }
    status.canonical_reason().unwrap_or("Error")
}

impl AppError {
    /// Converts this error into an HTTP response using explicit environment configuration.
    pub fn into_response_in_env(self, env: &crate::state::Environment) -> Response {
        let status = self.status_code();

        match self {
            Self::NotFound => problem_details_response(
                status,
                &problem(
                    status,
                    "Not Found",
                    "The requested resource was not found.",
                    "NOT_FOUND",
                    None,
                    None,
                ),
            ),
            Self::NotFoundWithDetail { message } => {
                warn!("not found: {}", message);
                let detail = if env.in_development() {
                    message
                } else {
                    "The requested resource was not found.".to_string()
                };
                problem_details_response(
                    status,
                    &problem(status, "Not Found", detail, "NOT_FOUND", None, None),
                )
            }
            Self::BadRequest { code, message } => {
                warn!("bad request: {}", message);
                let detail = if env.in_development() {
                    message
                } else {
                    "The request could not be processed.".to_string()
                };
                problem_details_response(
                    status,
                    &problem(status, "Bad Request", detail, code, None, None),
                )
            }
            Self::Unauthorized => problem_details_response(
                status,
                &problem(
                    status,
                    "Unauthorized",
                    "The request requires authentication.",
                    "UNAUTHORIZED",
                    None,
                    None,
                ),
            ),
            Self::Forbidden => problem_details_response(
                status,
                &problem(
                    status,
                    "Forbidden",
                    "The request is forbidden.",
                    "FORBIDDEN",
                    None,
                    None,
                ),
            ),
            Self::Validation { details } => problem_details_response(
                status,
                &problem(
                    status,
                    "Validation Failed",
                    "One or more fields failed validation.",
                    "VALIDATION_FAILED",
                    None,
                    Some(details),
                ),
            ),
            Self::Conflict { code, message } => {
                warn!("conflict: {}", message);
                let detail = if env.in_development() {
                    message
                } else {
                    "The request conflicts with the current state of the resource.".to_string()
                };
                problem_details_response(
                    status,
                    &problem(status, "Conflict", detail, code, None, None),
                )
            }
            Self::Internal { source, request_id } => {
                if let Some(ref bt) = source.backtrace {
                    error!(%source.message, span_context = ?source.span_context, backtrace = %bt, "internal server error");
                } else {
                    error!(%source.message, span_context = ?source.span_context, "internal server error");
                }
                let (detail, instance) = if env.in_development() {
                    (
                        format!("Internal Error: {}", source.message),
                        source.span_context.clone(),
                    )
                } else {
                    ("An unexpected error occurred.".to_string(), None)
                };
                let mut prob = problem(
                    status,
                    "Internal Server Error",
                    detail,
                    "INTERNAL_ERROR",
                    request_id,
                    None,
                );
                prob.instance = instance;
                problem_details_response(status, &prob)
            }
            Self::Public {
                status: custom_status,
                code,
                message,
            } => {
                // Developer-intentional client error: render as-is. Not
                // logged — it is intentional, not an internal failure.
                problem_details_response(
                    custom_status,
                    &ProblemDetails {
                        r#type: PROBLEM_TYPE_URI.to_string(),
                        title: title_for(custom_status).to_string(),
                        status: custom_status.as_u16(),
                        detail: message,
                        instance: None,
                        code: code.to_string(),
                        request_id: None,
                        details: None,
                    },
                )
            }
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // Why: rendering must follow the resolved environment consistently,
        // including under `#[cfg(test)]`. Forcing the test environment here
        // hid development/production Problem Details behaviour; `from_env()`
        // already resolves "test" while a test harness is active.
        let env = crate::state::Environment::from_env();
        self.into_response_in_env(&env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tokio;

    #[tokio::test]
    async fn maps_status_codes() {
        assert_eq!(AppError::NotFound.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(
            AppError::BadRequest {
                code: "BAD_REQUEST",
                message: "x".into(),
            }
            .status_code(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            AppError::Unauthorized.status_code(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(AppError::Forbidden.status_code(), StatusCode::FORBIDDEN);
        assert_eq!(
            AppError::Validation { details: vec![] }.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            AppError::Internal {
                source: InternalSource::new("x"),
                request_id: None,
            }
            .status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            AppError::Public {
                status: StatusCode::IM_A_TEAPOT,
                code: "TEAPOT",
                message: "x".into(),
            }
            .status_code(),
            StatusCode::IM_A_TEAPOT
        );
    }

    /// Extract the JSON body string from an IntoResponse.
    async fn body_of<T: IntoResponse>(resp: T) -> String {
        let response = resp.into_response();
        let (_parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await.unwrap();
        String::from_utf8_lossy(&bytes).to_string()
    }

    /// Extract and parse the JSON body from an IntoResponse.
    async fn body_json<T: IntoResponse>(resp: T) -> serde_json::Value {
        serde_json::from_str(&body_of(resp).await).expect("error body is valid JSON")
    }

    #[tokio::test]
    async fn not_found_body_is_safe() {
        // S-M4: NotFound renders a safe generic Problem Details body.
        let value = body_json(AppError::NotFound).await;
        assert_eq!(value["type"].as_str(), Some("about:blank"));
        assert_eq!(value["title"].as_str(), Some("Not Found"));
        assert_eq!(value["status"].as_u64(), Some(404));
        assert_eq!(
            value["detail"].as_str(),
            Some("The requested resource was not found.")
        );
        assert_eq!(value["code"].as_str(), Some("NOT_FOUND"));
        assert!(value["instance"].is_null());
        assert!(value["request_id"].is_null());
    }

    #[tokio::test]
    async fn unauthorized_body_is_safe() {
        let value = body_json(AppError::Unauthorized).await;
        assert_eq!(value["status"].as_u64(), Some(401));
        assert_eq!(value["code"].as_str(), Some("UNAUTHORIZED"));
        assert_eq!(value["title"].as_str(), Some("Unauthorized"));
    }

    #[tokio::test]
    async fn forbidden_body_is_safe() {
        let value = body_json(AppError::Forbidden).await;
        assert_eq!(value["status"].as_u64(), Some(403));
        assert_eq!(value["code"].as_str(), Some("FORBIDDEN"));
        assert_eq!(value["title"].as_str(), Some("Forbidden"));
    }

    #[tokio::test]
    async fn bad_request_generic_message_to_client() {
        // S-M4: BadRequest detail must NOT be echoed to clients.
        let body = body_of(AppError::BadRequest {
            code: "BAD_REQUEST",
            message: "leaky detail: password=xyz".into(),
        })
        .await;
        let value = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        assert_eq!(value["status"].as_u64(), Some(400));
        assert_eq!(value["code"].as_str(), Some("BAD_REQUEST"));
        assert_eq!(
            value["detail"].as_str(),
            Some("The request could not be processed.")
        );
        assert!(!body.contains("password=xyz"));
        assert!(!body.contains("leaky detail"));
    }

    #[tokio::test]
    async fn internal_generic_message_to_client() {
        // S-M4: Internal source must NOT be echoed to clients; request_id
        // is echoed so the client can reference it in support.
        let request_id = "req-123".to_string();
        let body = body_of(AppError::Internal {
            source: InternalSource::new("connection string: postgresql://user:pass@db"),
            request_id: Some(request_id.clone()),
        })
        .await;
        let value = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        assert_eq!(value["status"].as_u64(), Some(500));
        assert_eq!(value["code"].as_str(), Some("INTERNAL_ERROR"));
        assert_eq!(
            value["detail"].as_str(),
            Some("An unexpected error occurred.")
        );
        assert_eq!(value["request_id"].as_str(), Some("req-123"));
        assert!(!body.contains("postgresql://"));
        assert!(!body.contains("connection string"));
    }

    #[tokio::test]
    async fn validation_body_has_details() {
        let body = body_of(AppError::Validation {
            details: vec![ValidationErrorDetail {
                field: "email".to_string(),
                message: "invalid format".to_string(),
            }],
        })
        .await;
        let value = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        assert_eq!(value["status"].as_u64(), Some(422));
        assert_eq!(value["code"].as_str(), Some("VALIDATION_FAILED"));
        assert_eq!(value["title"].as_str(), Some("Validation Failed"));
        let details = value["details"].as_array().expect("details array present");
        assert_eq!(details.len(), 1);
        assert_eq!(details[0]["field"].as_str(), Some("email"));
        assert_eq!(details[0]["message"].as_str(), Some("invalid format"));
    }

    #[tokio::test]
    async fn bad_request_surfaces_message_in_development() {
        let dev_env = crate::state::Environment::new("development");
        let resp = AppError::BadRequest {
            code: "MISSING_PARAM",
            message: "missing parameter: project_id".into(),
        }
        .into_response_in_env(&dev_env);
        let body = body_of(resp).await;
        let value = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        assert_eq!(value["status"].as_u64(), Some(400));
        assert_eq!(value["code"].as_str(), Some("MISSING_PARAM"));
        assert_eq!(
            value["detail"].as_str(),
            Some("missing parameter: project_id")
        );
    }

    #[tokio::test]
    async fn internal_surfaces_diagnostics_in_development() {
        let dev_env = crate::state::Environment::new("development");
        let resp = AppError::Internal {
            source: InternalSource::new("database socket timeout").with_span_context("span-456"),
            request_id: Some("req-dev-1".into()),
        }
        .into_response_in_env(&dev_env);
        let body = body_of(resp).await;
        let value = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        assert_eq!(value["status"].as_u64(), Some(500));
        assert_eq!(
            value["detail"].as_str(),
            Some("Internal Error: database socket timeout")
        );
        assert_eq!(value["instance"].as_str(), Some("span-456"));
    }

    #[tokio::test]
    async fn into_response_matches_explicit_environment_rendering() {
        // `IntoResponse` must not special-case the test harness: it must render
        // identically to `into_response_in_env(&Environment::from_env())`.
        let env = crate::state::Environment::from_env();
        let make = || AppError::Internal {
            source: InternalSource::new("boom").with_span_context("span-1"),
            request_id: Some("req-1".into()),
        };
        let implicit = body_json(make().into_response()).await;
        let explicit = body_json(make().into_response_in_env(&env)).await;
        assert_eq!(implicit, explicit);
    }

    #[tokio::test]
    async fn public_error_uses_custom_status_and_message() {
        // Public errors are developer-intentional: custom status and message
        // are rendered to the client as-is, and nothing is logged server-side.
        let body = body_of(AppError::Public {
            status: StatusCode::IM_A_TEAPOT,
            code: "TEAPOT_ERROR",
            message: "I am a teapot.".into(),
        })
        .await;
        let value = serde_json::from_str::<serde_json::Value>(&body).unwrap();
        assert_eq!(value["status"].as_u64(), Some(418));
        assert_eq!(value["code"].as_str(), Some("TEAPOT_ERROR"));
        assert_eq!(value["detail"].as_str(), Some("I am a teapot."));
    }

    #[tokio::test]
    async fn problem_details_has_standard_fields() {
        // Every Problem Details body carries the standard RFC 9457 fields.
        let value = body_json(AppError::NotFound).await;
        for field in [
            "type",
            "title",
            "status",
            "detail",
            "instance",
            "code",
            "request_id",
        ] {
            assert!(
                value.get(field).is_some(),
                "Problem Details body missing field {field}"
            );
        }
        assert_eq!(value["type"].as_str(), Some("about:blank"));
        assert!(value["instance"].is_null());
        assert!(value["request_id"].is_null());
    }

    #[tokio::test]
    async fn foundation_error_renders_rfc9457_problem_details_and_redacts_internal_in_prod() {
        let prod_env = crate::state::Environment::new("production");
        let dev_env = crate::state::Environment::new("development");

        let prod_resp = AppError::internal("db password leaked").into_response_in_env(&prod_env);
        assert_eq!(prod_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            prod_resp
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );
        let prod_bytes = axum::body::to_bytes(prod_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let prod_json: serde_json::Value = serde_json::from_slice(&prod_bytes).unwrap();
        assert_eq!(prod_json["type"].as_str(), Some("about:blank"));
        assert_eq!(prod_json["status"].as_u64(), Some(500));
        assert_eq!(prod_json["code"].as_str(), Some("INTERNAL_ERROR"));
        assert!(
            !prod_json["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("db password leaked")
        );

        let dev_resp = AppError::internal("db password leaked").into_response_in_env(&dev_env);
        assert_eq!(dev_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let dev_bytes = axum::body::to_bytes(dev_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let dev_json: serde_json::Value = serde_json::from_slice(&dev_bytes).unwrap();
        assert!(
            dev_json["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("db password leaked")
        );
    }

    #[tokio::test]
    async fn conflict_error_maps_to_409_problem_details() {
        let prod_env = crate::state::Environment::new("production");
        let dev_env = crate::state::Environment::new("development");

        let prod_resp =
            AppError::conflict("version mismatch on secret_entity").into_response_in_env(&prod_env);
        assert_eq!(prod_resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            prod_resp
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );
        let prod_bytes = to_bytes(prod_resp.into_body(), usize::MAX).await.unwrap();
        let prod_value: serde_json::Value = serde_json::from_slice(&prod_bytes).unwrap();
        assert_eq!(prod_value["status"].as_u64(), Some(409));
        assert_eq!(prod_value["title"].as_str(), Some("Conflict"));
        assert_eq!(prod_value["code"].as_str(), Some("CONFLICT"));
        assert_eq!(
            prod_value["detail"].as_str(),
            Some("The request conflicts with the current state of the resource.")
        );
        assert!(
            !prod_value["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("version mismatch")
        );

        let dev_resp =
            AppError::conflict("version mismatch on secret_entity").into_response_in_env(&dev_env);
        assert_eq!(dev_resp.status(), StatusCode::CONFLICT);
        let dev_bytes = to_bytes(dev_resp.into_body(), usize::MAX).await.unwrap();
        let dev_value: serde_json::Value = serde_json::from_slice(&dev_bytes).unwrap();
        assert_eq!(
            dev_value["detail"].as_str(),
            Some("version mismatch on secret_entity")
        );
    }

    #[tokio::test]
    async fn app_error_not_found_redacts_detail_in_production_and_shows_in_development() {
        let prod_env = crate::state::Environment::new("production");
        let dev_env = crate::state::Environment::new("development");

        let prod_resp =
            AppError::not_found("internal row id 42 missing").into_response_in_env(&prod_env);
        assert_eq!(prod_resp.status(), StatusCode::NOT_FOUND);
        let prod_bytes = to_bytes(prod_resp.into_body(), usize::MAX).await.unwrap();
        let prod_json: serde_json::Value = serde_json::from_slice(&prod_bytes).unwrap();
        assert_eq!(prod_json["code"], "NOT_FOUND");
        assert_eq!(prod_json["detail"], "The requested resource was not found.");

        let dev_resp =
            AppError::not_found("internal row id 42 missing").into_response_in_env(&dev_env);
        assert_eq!(dev_resp.status(), StatusCode::NOT_FOUND);
        let dev_bytes = to_bytes(dev_resp.into_body(), usize::MAX).await.unwrap();
        let dev_json: serde_json::Value = serde_json::from_slice(&dev_bytes).unwrap();
        assert_eq!(dev_json["code"], "NOT_FOUND");
        assert_eq!(dev_json["detail"], "internal row id 42 missing");
    }
}
