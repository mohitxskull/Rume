use thiserror::Error;

use rume_foundation::state::Environment;

use super::super::ScimErrorResponse;

/// Errors returned by [`ScimStore`](super::api::ScimStore) operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ScimStoreError {
    /// The requested resource does not exist.
    #[error("{resource_type} '{id}' not found")]
    NotFound {
        /// Resource type (`User` or `Group`).
        resource_type: &'static str,
        /// Resource identifier.
        id: String,
    },
    /// The write conflicts with the current resource state.
    #[error("conflict: {detail}")]
    Conflict {
        /// Conflict details.
        detail: String,
    },
    /// An `If-Match` precondition failed.
    #[error("precondition failed: {detail}")]
    PreconditionFailed {
        /// Precondition details.
        detail: String,
    },
    /// The request is malformed.
    #[error("bad request: {detail}")]
    BadRequest {
        /// Optional SCIM error type.
        scim_type: Option<&'static str>,
        /// Error details.
        detail: String,
    },
    /// An internal store error occurred.
    #[error("internal store error: {0}")]
    Internal(String),
}

impl ScimStoreError {
    /// Returns the HTTP status code corresponding to this error.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound { .. } => 404,
            Self::Conflict { .. } => 409,
            Self::PreconditionFailed { .. } => 412,
            Self::BadRequest { .. } => 400,
            Self::Internal(_) => 500,
        }
    }

    /// Converts this error into an RFC 7644 [`ScimErrorResponse`].
    ///
    /// Internal store details can name tables, queries, or row data: they are
    /// logged server-side and redacted unless `environment` is a development
    /// environment.
    pub fn to_scim_error(&self, environment: &Environment) -> ScimErrorResponse {
        match self {
            Self::NotFound { .. } => ScimErrorResponse::new(404, None, Some(&self.to_string())),
            Self::Conflict { detail } => {
                ScimErrorResponse::new(409, Some("uniqueness"), Some(detail))
            }
            Self::PreconditionFailed { detail } => ScimErrorResponse::new(412, None, Some(detail)),
            Self::BadRequest { scim_type, detail } => {
                ScimErrorResponse::new(400, *scim_type, Some(detail))
            }
            Self::Internal(detail) => {
                if environment.in_development() {
                    ScimErrorResponse::new(500, None, Some(detail))
                } else {
                    tracing::error!(error = %detail, "SCIM store internal error");
                    ScimErrorResponse::new(500, None, Some("An unexpected error occurred."))
                }
            }
        }
    }
}
