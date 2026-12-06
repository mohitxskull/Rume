//! `AppError` to `async_graphql::Error` mapping with structured extensions.

use async_graphql::ErrorExtensions as _;
use rume_foundation::error::AppError;
use rume_foundation::state::Environment;

/// Maps a [`rume_foundation::error::AppError`] to an [`async_graphql::Error`] with
/// structured `code` and `status` extensions.
pub fn app_error_to_graphql(err: &AppError) -> async_graphql::Error {
    app_error_to_graphql_in_env(err, &Environment::for_error_rendering())
}

/// Maps an [`AppError`] to an [`async_graphql::Error`] using explicit
/// environment configuration for redaction.
///
/// The `code` extension is [`AppError::machine_code`] and the message is
/// [`AppError::public_message`], so GraphQL agrees with HTTP and gRPC.
pub fn app_error_to_graphql_in_env(err: &AppError, env: &Environment) -> async_graphql::Error {
    let status = err.status_code().as_u16();
    let message = err.public_message(env).into_owned();
    let code = err.machine_code();

    let validation_details = match err {
        AppError::Validation { details } => serde_json::to_value(details)
            .ok()
            .and_then(|v| async_graphql::Value::from_json(v).ok()),
        _ => None,
    };

    async_graphql::Error::new(message).extend_with(|_, e| {
        e.set("code", code);
        e.set("status", status);
        if let Some(details) = validation_details {
            e.set("details", details);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use rume_foundation::error::{InternalSource, ValidationErrorDetail};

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
                status: axum::http::StatusCode::IM_A_TEAPOT,
                code: "TEAPOT_ERROR",
                message: "I am a teapot.".into(),
            },
        ]
    }

    fn extension(error: &async_graphql::Error, key: &str) -> serde_json::Value {
        let value = error
            .extensions
            .as_ref()
            .and_then(|extensions| extensions.get(key))
            .unwrap_or_else(|| panic!("missing GraphQL extension {key}"));
        serde_json::to_value(value).expect("extension is serializable")
    }

    async fn http_body(err: AppError, env: &Environment) -> String {
        let response = err.into_response_in_env(env);
        let (_parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX)
            .await
            .expect("problem details body is readable");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn cross_transport_matrix_graphql_matches_http_codes_and_messages() {
        let dev = Environment::new("development");
        let prod = Environment::new("production");

        for env in [&dev, &prod] {
            for err in sample_errors() {
                let expected_code = err.machine_code();
                let expected_message = err.public_message(env).into_owned();
                let expected_status = err.status_code().as_u16();

                let graphql = app_error_to_graphql_in_env(&err, env);
                assert_eq!(graphql.message, expected_message);
                assert_eq!(extension(&graphql, "code"), expected_code);
                assert_eq!(extension(&graphql, "status"), expected_status);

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
                    assert!(!graphql.message.contains("secret detail"));
                    assert!(!body.contains("secret detail"));
                }
            }
        }
    }

    #[test]
    fn unknown_environment_never_leaks_diagnostics_over_graphql() {
        for env in [Environment::new(""), Environment::new("unknown")] {
            for err in sample_errors() {
                let graphql = app_error_to_graphql_in_env(&err, &env);
                assert!(
                    !graphql.message.contains("secret detail"),
                    "environment '{}' leaked diagnostics: {}",
                    env.name(),
                    graphql.message
                );
            }
        }
    }

    #[test]
    fn validation_details_are_preserved_in_graphql_extensions() {
        let details = vec![ValidationErrorDetail {
            field: "email".into(),
            message: "must be a valid email".into(),
        }];
        let graphql = app_error_to_graphql_in_env(
            &AppError::Validation {
                details: details.clone(),
            },
            &Environment::new("production"),
        );
        let expected = serde_json::to_value(&details).expect("details serialize");
        assert_eq!(extension(&graphql, "details"), expected);
    }
}

#[cfg(test)]
mod environment_redaction_tests {
    use super::*;

    #[tokio::test]
    async fn default_mapper_uses_the_scoped_environment() {
        let err = Environment::new("production")
            .scope(async { app_error_to_graphql(&AppError::internal("secret detail")) })
            .await;
        assert!(!err.message.contains("secret detail"));
    }
}
