//! `AppError` <-> `tonic::Status` mapping.
//!
//! Outbound errors carry a stable machine code in the `x-rume-error-code`
//! metadata so the receiving side can rebuild the original [`AppError`]
//! variant instead of guessing from the coarser gRPC status code.

use axum::http::StatusCode;
use rume_foundation::error::{AppError, ValidationErrorDetail};
use rume_foundation::state::Environment;
use tonic::metadata::{MetadataKey, MetadataValue};
use tonic::{Code, Status};

/// Metadata key carrying Rume's stable error machine code across gRPC.
pub const ERROR_CODE_METADATA: &str = "x-rume-error-code";

/// Binary metadata key carrying structured validation error details.
pub const ERROR_DETAILS_METADATA: &str = "x-rume-error-details-bin";

// Why: gRPC metadata is ASCII unless the key is binary, and validation
// messages are arbitrary UTF-8. Encode records with separator characters that
// are escaped inside each field, then send the UTF-8 bytes through a `-bin`
// metadata entry so nothing is lost or mangled in transit.
const DETAIL_FIELD_SEP: char = '\u{1f}';
const DETAIL_RECORD_SEP: char = '\u{1e}';

fn escape_detail(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\u{1e}' => out.push_str("\\e"),
            '\u{1f}' => out.push_str("\\f"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_detail(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('e') => out.push('\u{1e}'),
            Some('f') => out.push('\u{1f}'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn encode_validation_details(details: &[ValidationErrorDetail]) -> String {
    let record_sep = DETAIL_RECORD_SEP.to_string();
    details
        .iter()
        .map(|detail| {
            format!(
                "{}{}{}",
                escape_detail(&detail.field),
                DETAIL_FIELD_SEP,
                escape_detail(&detail.message)
            )
        })
        .collect::<Vec<_>>()
        .join(&record_sep)
}

fn decode_validation_details(encoded: &str) -> Vec<ValidationErrorDetail> {
    if encoded.is_empty() {
        return Vec::new();
    }
    encoded
        .split(DETAIL_RECORD_SEP)
        .filter_map(|record| {
            let (field, message) = record.split_once(DETAIL_FIELD_SEP)?;
            Some(ValidationErrorDetail {
                field: unescape_detail(field),
                message: unescape_detail(message),
            })
        })
        .collect()
}

fn with_metadata(mut status: Status, err: &AppError) -> Status {
    if let Ok(value) = MetadataValue::try_from(err.machine_code()) {
        status
            .metadata_mut()
            .insert(MetadataKey::from_static(ERROR_CODE_METADATA), value);
    }
    if let AppError::Validation { details } = err {
        let encoded = encode_validation_details(details);
        status.metadata_mut().insert_bin(
            MetadataKey::from_static(ERROR_DETAILS_METADATA),
            MetadataValue::from_bytes(encoded.as_bytes()),
        );
    }
    status
}

/// Maps a [`rume_foundation::error::AppError`] to a canonical [`tonic::Status`].
///
/// The status carries the stable Rume machine code in
/// [`ERROR_CODE_METADATA`] so [`status_to_app_error`] can round-trip the
/// shared variants. Diagnostic details of [`AppError::Internal`] are only
/// placed in the status message in an explicitly configured development
/// environment.
pub fn app_error_to_status(err: &AppError) -> Status {
    app_error_to_status_in_env(
        err,
        &rume_foundation::state::Environment::for_error_rendering(),
    )
}

/// Maps an [`AppError`] to a canonical [`tonic::Status`] using explicit
/// environment configuration for redaction.
///
/// The status carries the same machine code as HTTP and GraphQL in
/// [`ERROR_CODE_METADATA`], and [`AppError::Validation`] details in
/// [`ERROR_DETAILS_METADATA`] so they survive a round trip.
pub fn app_error_to_status_in_env(err: &AppError, env: &Environment) -> Status {
    let message = err.public_message(env).into_owned();
    let status = match err {
        AppError::NotFound | AppError::NotFoundWithDetail { .. } => Status::not_found(message),
        AppError::BadRequest { .. } => Status::invalid_argument(message),
        AppError::Unauthorized => Status::unauthenticated(message),
        AppError::Forbidden => Status::permission_denied(message),
        AppError::Validation { .. } => Status::invalid_argument(message),
        AppError::Conflict { .. } => Status::already_exists(message),
        // Why: [`AppError::public_message`] already redacts the diagnostic
        // source outside development; never touch `source.message` here.
        AppError::Internal { .. } => Status::internal(message),
        AppError::Public { status, .. } => match *status {
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                Status::invalid_argument(message)
            }
            StatusCode::UNAUTHORIZED => Status::unauthenticated(message),
            StatusCode::FORBIDDEN => Status::permission_denied(message),
            StatusCode::NOT_FOUND => Status::not_found(message),
            StatusCode::CONFLICT => Status::already_exists(message),
            StatusCode::PRECONDITION_FAILED => Status::failed_precondition(message),
            StatusCode::TOO_MANY_REQUESTS => Status::resource_exhausted(message),
            StatusCode::NOT_IMPLEMENTED => Status::unimplemented(message),
            StatusCode::SERVICE_UNAVAILABLE => Status::unavailable(message),
            StatusCode::GATEWAY_TIMEOUT => Status::deadline_exceeded(message),
            s if s.is_client_error() => Status::invalid_argument(message),
            _ => Status::internal(message),
        },
    };
    with_metadata(status, err)
}

/// Maps a [`tonic::Status`] received from a peer back to an [`AppError`].
///
/// Application-level codes keep the peer's safe message. Transport-level
/// failures (`UNAVAILABLE`, `DEADLINE_EXCEEDED`, `CANCELLED`, `UNKNOWN`,
/// `INTERNAL`, `DATA_LOSS`) are logged locally and collapsed to opaque errors
/// so raw tonic/socket diagnostics never reach the caller.
pub fn status_to_app_error(status: &Status) -> AppError {
    let message = status.message();

    if let Some(code) = status
        .metadata()
        .get(ERROR_CODE_METADATA)
        .and_then(|value| value.to_str().ok())
    {
        match code {
            "NOT_FOUND" => return AppError::not_found(message),
            "UNAUTHORIZED" => return AppError::Unauthorized,
            "FORBIDDEN" => return AppError::Forbidden,
            "VALIDATION_FAILED" => {
                let details = status
                    .metadata()
                    .get_bin(ERROR_DETAILS_METADATA)
                    .and_then(|value| value.to_bytes().ok())
                    .map(|bytes| decode_validation_details(&String::from_utf8_lossy(&bytes)))
                    .unwrap_or_default();
                return AppError::Validation { details };
            }
            "INTERNAL_ERROR" | "INTERNAL" => {
                tracing::error!(
                    grpc.code = ?status.code(),
                    grpc.message = message,
                    "upstream gRPC internal error"
                );
                return AppError::internal("upstream service error");
            }
            _ => {}
        }
    }

    match status.code() {
        Code::Ok => AppError::internal("upstream gRPC call returned OK as an error"),
        Code::Cancelled => {
            tracing::warn!(grpc.message = message, "upstream gRPC call cancelled");
            AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "SERVICE_CANCELLED",
                message: "The upstream service cancelled the call.".to_string(),
            }
        }
        Code::Unknown => {
            tracing::error!(grpc.message = message, "unknown upstream gRPC error");
            AppError::internal("upstream service error")
        }
        Code::InvalidArgument => AppError::bad_request(message),
        Code::DeadlineExceeded => AppError::Public {
            status: StatusCode::GATEWAY_TIMEOUT,
            code: "SERVICE_TIMEOUT",
            message: "The upstream service timed out.".to_string(),
        },
        Code::NotFound => AppError::not_found(message),
        Code::AlreadyExists => AppError::conflict(message),
        Code::PermissionDenied => AppError::Forbidden,
        Code::ResourceExhausted => AppError::Public {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "TOO_MANY_REQUESTS",
            message: "The upstream service is rate limited.".to_string(),
        },
        Code::FailedPrecondition => {
            tracing::warn!(grpc.message = message, "upstream gRPC precondition failed");
            AppError::Public {
                status: StatusCode::PRECONDITION_FAILED,
                code: "PRECONDITION_FAILED",
                message: "The upstream service rejected the request state.".to_string(),
            }
        }
        Code::Aborted => {
            tracing::warn!(grpc.message = message, "upstream gRPC call aborted");
            AppError::Public {
                status: StatusCode::CONFLICT,
                code: "ABORTED",
                message: "The upstream service aborted the request.".to_string(),
            }
        }
        Code::OutOfRange => AppError::bad_request(message),
        Code::Unimplemented => AppError::Public {
            status: StatusCode::NOT_IMPLEMENTED,
            code: "NOT_IMPLEMENTED",
            message: "The upstream service does not implement this operation.".to_string(),
        },
        Code::Internal => {
            tracing::error!(grpc.message = message, "upstream gRPC internal error");
            AppError::internal("upstream service error")
        }
        Code::Unavailable => {
            tracing::warn!(grpc.message = message, "upstream gRPC service unavailable");
            AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "SERVICE_UNAVAILABLE",
                message: "The upstream service is unavailable.".to_string(),
            }
        }
        Code::DataLoss => {
            tracing::error!(grpc.message = message, "upstream gRPC data loss");
            AppError::internal("upstream service error")
        }
        Code::Unauthenticated => AppError::Unauthorized,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_foundation::error::{InternalSource, ValidationErrorDetail};

    fn round_trip(err: AppError) -> AppError {
        status_to_app_error(&app_error_to_status(&err))
    }

    #[test]
    fn app_error_status_mapping_table_round_trips_shared_variants() {
        assert!(matches!(
            round_trip(AppError::NotFound),
            AppError::NotFound | AppError::NotFoundWithDetail { .. }
        ));
        assert!(matches!(
            round_trip(AppError::not_found("order missing")),
            AppError::NotFoundWithDetail { .. }
        ));
        assert!(matches!(
            round_trip(AppError::bad_request("bad input")),
            AppError::BadRequest { .. }
        ));
        assert!(matches!(
            round_trip(AppError::Unauthorized),
            AppError::Unauthorized
        ));
        assert!(matches!(
            round_trip(AppError::Forbidden),
            AppError::Forbidden
        ));
        let validation = round_trip(AppError::Validation {
            details: vec![ValidationErrorDetail {
                field: "email".to_string(),
                message: "invalid".to_string(),
            }],
        });
        match validation {
            AppError::Validation { details } => {
                assert_eq!(details.len(), 1);
                assert_eq!(details[0].field, "email");
                assert_eq!(details[0].message, "invalid");
            }
            other => panic!("expected validation error, got {other:?}"),
        }
        assert!(matches!(
            round_trip(AppError::conflict("duplicate")),
            AppError::Conflict { .. }
        ));

        let internal = round_trip(AppError::Internal {
            source: InternalSource::new("secret db password"),
            request_id: None,
        });
        assert!(matches!(internal, AppError::Internal { .. }));
        assert!(!format!("{internal:?}").contains("secret db password"));

        assert_eq!(
            round_trip(AppError::Public {
                status: StatusCode::TOO_MANY_REQUESTS,
                code: "RATE_LIMITED",
                message: "slow down".to_string(),
            })
            .status_code(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            round_trip(AppError::Public {
                status: StatusCode::BAD_GATEWAY,
                code: "UPSTREAM_BAD_GATEWAY",
                message: "upstream failed".to_string(),
            })
            .status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn raw_status_mapping_never_leaks_transport_diagnostics() {
        let unavailable = Status::unavailable(
            "tcp connect error: Connection refused (os error 111) at 10.0.0.7:8080",
        );
        let mapped = status_to_app_error(&unavailable);
        assert!(matches!(
            mapped,
            AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "SERVICE_UNAVAILABLE",
                ..
            }
        ));
        assert!(!mapped.to_string().contains("10.0.0.7"));

        let internal = status_to_app_error(&Status::internal("raw database password"));
        assert!(matches!(internal, AppError::Internal { .. }));
        assert!(!format!("{internal:?}").contains("raw database password"));

        assert!(matches!(
            status_to_app_error(&Status::invalid_argument("bad field")),
            AppError::BadRequest { .. }
        ));
        assert!(matches!(
            status_to_app_error(&Status::not_found("missing")),
            AppError::NotFoundWithDetail { .. }
        ));
        assert!(matches!(
            status_to_app_error(&Status::permission_denied("nope")),
            AppError::Forbidden
        ));
        assert_eq!(
            status_to_app_error(&Status::deadline_exceeded("too slow")).status_code(),
            StatusCode::GATEWAY_TIMEOUT
        );
    }

    /// Every `AppError` variant, rebuilt per iteration because `AppError` is
    /// not `Clone` and HTTP rendering consumes it.
    fn sample_errors() -> Vec<AppError> {
        vec![
            AppError::NotFound,
            AppError::not_found("secret detail: row 42"),
            AppError::BadRequest {
                code: "BAD_REQUEST",
                message: "secret detail: bad input".into(),
            },
            AppError::Unauthorized,
            AppError::Forbidden,
            AppError::Validation {
                details: vec![ValidationErrorDetail {
                    field: "email".into(),
                    message: "invalid format".into(),
                }],
            },
            AppError::Conflict {
                code: "CONFLICT",
                message: "secret detail: version mismatch".into(),
            },
            AppError::Internal {
                source: InternalSource::new("secret detail: db password"),
                request_id: Some("req-matrix".into()),
            },
            AppError::Public {
                status: StatusCode::IM_A_TEAPOT,
                code: "TEAPOT_ERROR",
                message: "I am a teapot.".into(),
            },
        ]
    }

    async fn http_body(err: AppError, env: &Environment) -> String {
        let response = err.into_response_in_env(env);
        let (_parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .expect("problem details body is readable");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn cross_transport_matrix_grpc_matches_http_codes_and_messages() {
        let dev = Environment::new("development");
        let prod = Environment::new("production");

        for env in [&dev, &prod] {
            for err in sample_errors() {
                let expected_code = err.machine_code();
                let expected_message = err.public_message(env).into_owned();

                let status = app_error_to_status_in_env(&err, env);
                assert_eq!(
                    status
                        .metadata()
                        .get(ERROR_CODE_METADATA)
                        .and_then(|value| value.to_str().ok()),
                    Some(expected_code),
                    "gRPC machine code must match the canonical code"
                );
                assert_eq!(status.message(), expected_message.as_str());

                let body = http_body(err, env).await;
                assert!(
                    body.contains(&format!("\"code\":\"{expected_code}\"")),
                    "HTTP body must carry canonical code {expected_code}: {body}"
                );
                assert!(
                    body.contains(expected_message.as_str()),
                    "HTTP body must carry canonical message: {body}"
                );

                if !env.in_development() {
                    assert!(!status.message().contains("secret detail"));
                    assert!(!body.contains("secret detail"));
                }
            }
        }
    }

    #[test]
    fn validation_details_round_trip_through_binary_metadata() {
        let details = vec![
            ValidationErrorDetail {
                field: "naïve\\field".into(),
                message: "line\n\u{1f}separator\u{1e}record".into(),
            },
            ValidationErrorDetail {
                field: "email".into(),
                message: "must be a valid email".into(),
            },
        ];
        let status = app_error_to_status_in_env(
            &AppError::Validation {
                details: details.clone(),
            },
            &Environment::new("production"),
        );
        match status_to_app_error(&status) {
            AppError::Validation {
                details: round_tripped,
            } => {
                assert_eq!(round_tripped, details);
            }
            other => panic!("expected validation error, got {other:?}"),
        }
    }

    #[test]
    fn unknown_environment_never_leaks_diagnostics_over_grpc() {
        for env in [Environment::new(""), Environment::new("unknown")] {
            for err in sample_errors() {
                let status = app_error_to_status_in_env(&err, &env);
                assert!(
                    !status.message().contains("secret detail"),
                    "environment '{}' leaked diagnostics: {}",
                    env.name(),
                    status.message()
                );
            }
        }
    }
}

#[cfg(test)]
mod environment_redaction_tests {
    use super::*;

    #[tokio::test]
    async fn default_mapper_uses_the_scoped_environment() {
        let status = rume_foundation::state::Environment::new("production")
            .scope(async { app_error_to_status(&AppError::internal("secret detail")) })
            .await;
        assert!(!status.message().contains("secret detail"));
    }
}
