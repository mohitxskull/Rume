//! `AppError` <-> `tonic::Status` mapping.
//!
//! Outbound errors carry a stable machine code in the `x-rume-error-code`
//! metadata so the receiving side can rebuild the original [`AppError`]
//! variant instead of guessing from the coarser gRPC status code.

use axum::http::StatusCode;
use rume_foundation::error::AppError;
use tonic::metadata::{MetadataKey, MetadataValue};
use tonic::{Code, Status};

/// Metadata key carrying Rume's stable error machine code across gRPC.
pub const ERROR_CODE_METADATA: &str = "x-rume-error-code";

fn machine_code(err: &AppError) -> &'static str {
    match err {
        AppError::NotFound | AppError::NotFoundWithDetail { .. } => "NOT_FOUND",
        AppError::BadRequest { code, .. } => code,
        AppError::Unauthorized => "UNAUTHORIZED",
        AppError::Forbidden => "FORBIDDEN",
        AppError::Validation { .. } => "VALIDATION_FAILED",
        AppError::Conflict { code, .. } => code,
        AppError::Internal { .. } => "INTERNAL",
        AppError::Public { code, .. } => code,
    }
}

fn with_machine_code(status: Status, err: &AppError) -> Status {
    let mut status = status;
    if let Ok(value) = MetadataValue::try_from(machine_code(err)) {
        status
            .metadata_mut()
            .insert(MetadataKey::from_static(ERROR_CODE_METADATA), value);
    }
    status
}

/// Maps a [`rume_foundation::error::AppError`] to a canonical [`tonic::Status`].
///
/// The status carries the stable Rume machine code in
/// [`ERROR_CODE_METADATA`] so [`status_to_app_error`] can round-trip the
/// shared variants. Diagnostic details of [`AppError::Internal`] are never
/// placed in the status message.
pub fn app_error_to_status(err: &AppError) -> Status {
    let status = match err {
        AppError::NotFound => Status::not_found("not found"),
        AppError::NotFoundWithDetail { message } => Status::not_found(message),
        AppError::BadRequest { message, .. } => Status::invalid_argument(message),
        AppError::Unauthorized => Status::unauthenticated("unauthorized"),
        AppError::Forbidden => Status::permission_denied("forbidden"),
        AppError::Validation { details } => {
            if details.is_empty() {
                Status::invalid_argument("validation failed")
            } else {
                let summary = details
                    .iter()
                    .map(|d| format!("{}: {}", d.field, d.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                Status::invalid_argument(summary)
            }
        }
        AppError::Conflict { message, .. } => Status::already_exists(message),
        // Why: never expose internal diagnostic `source.message` to gRPC callers.
        AppError::Internal { .. } => Status::internal("internal server error"),
        AppError::Public {
            status, message, ..
        } => match *status {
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
    with_machine_code(status, err)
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
                return AppError::Validation {
                    details: Vec::new(),
                };
            }
            "INTERNAL" => {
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
        Code::FailedPrecondition => AppError::Public {
            status: StatusCode::PRECONDITION_FAILED,
            code: "PRECONDITION_FAILED",
            message: message.to_string(),
        },
        Code::Aborted => AppError::Public {
            status: StatusCode::CONFLICT,
            code: "ABORTED",
            message: message.to_string(),
        },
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
        assert!(matches!(
            round_trip(AppError::Validation {
                details: vec![ValidationErrorDetail {
                    field: "email".to_string(),
                    message: "invalid".to_string(),
                }],
            }),
            AppError::Validation { .. }
        ));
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
}
