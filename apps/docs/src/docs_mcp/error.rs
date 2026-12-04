//! Structured tool errors with stable JSON-RPC codes.

use rume_ai::RpcError;
use serde_json::json;
use thiserror::Error;

/// A path is outside the docs/source allowlist.
pub const PATH_NOT_ALLOWED: i64 = -32010;
/// An allowlisted path or heading does not exist in the index.
pub const NOT_FOUND: i64 = -32011;
/// A requested docs version is not indexed by this server.
pub const VERSION_UNAVAILABLE: i64 = -32012;

/// Errors returned by the docs/source tools.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DocsError {
    /// The path escapes the repository, contains `..`, or is not allowlisted.
    #[error("path not allowed: {0}")]
    PathNotAllowed(String),
    /// The path, heading, or page is not present in the index.
    #[error("not found: {0}")]
    NotFound(String),
    /// The requested version is not available from this server.
    #[error("version unavailable: '{requested}' (available: {available:?})")]
    VersionUnavailable {
        /// Version the caller asked for.
        requested: String,
        /// Versions this server can serve.
        available: Vec<String>,
    },
    /// An argument is missing or malformed.
    #[error("invalid params: {0}")]
    InvalidParams(String),
    /// The index could not be built or a response could not be serialized.
    #[error("internal error: {0}")]
    Internal(String),
}

/// JSON-RPC invalid params.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC internal error.
pub const INTERNAL_ERROR: i64 = -32603;

impl DocsError {
    /// Stable JSON-RPC error code.
    pub fn code(&self) -> i64 {
        match self {
            Self::PathNotAllowed(_) => PATH_NOT_ALLOWED,
            Self::NotFound(_) => NOT_FOUND,
            Self::VersionUnavailable { .. } => VERSION_UNAVAILABLE,
            Self::InvalidParams(_) => INVALID_PARAMS,
            Self::Internal(_) => INTERNAL_ERROR,
        }
    }

    /// Actionable help attached to the error as `data.help`.
    pub fn help(&self) -> String {
        match self {
            Self::PathNotAllowed(_) => format!(
                "Source tools only read allowlisted files ({}). Run list_source to see indexed paths.",
                crate::docs_mcp::index::SOURCE_ALLOWLIST.join(", ")
            ),
            Self::NotFound(_) => {
                "Run list_docs or list_source to see what this server has indexed.".to_string()
            }
            Self::VersionUnavailable { available, .. } => format!(
                "Pass one of the indexed versions [{}] or omit 'version'.",
                available.join(", ")
            ),
            Self::InvalidParams(_) => {
                "Run tools/list to see each tool's accepted arguments.".to_string()
            }
            Self::Internal(_) => "Check the server diagnostics on stderr and retry.".to_string(),
        }
    }

    /// Converts the error into a structured JSON-RPC error object.
    pub fn to_rpc_error(&self, version: &str, sha: &str) -> RpcError {
        let mut data = json!({
            "help": self.help(),
            "version": version,
            "sha": sha,
        });
        match self {
            Self::PathNotAllowed(path) | Self::NotFound(path) => {
                data["path"] = json!(path);
            }
            Self::VersionUnavailable {
                requested,
                available,
            } => {
                data["requested"] = json!(requested);
                data["available"] = json!(available);
            }
            Self::InvalidParams(_) | Self::Internal(_) => {}
        }
        RpcError {
            code: self.code(),
            message: self.to_string(),
            data: Some(data),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_structured_data_are_stable() {
        let path = DocsError::PathNotAllowed("AGENTS.md".to_string());
        assert_eq!(path.code(), PATH_NOT_ALLOWED);
        let rpc = path.to_rpc_error("0.1.0", "abc");
        assert_eq!(rpc.data.as_ref().expect("data")["path"], "AGENTS.md");
        assert_eq!(rpc.data.as_ref().expect("data")["version"], "0.1.0");

        let version = DocsError::VersionUnavailable {
            requested: "9.9".to_string(),
            available: vec!["0.1.0".to_string()],
        };
        assert_eq!(version.code(), VERSION_UNAVAILABLE);
        let rpc = version.to_rpc_error("0.1.0", "abc");
        assert_eq!(rpc.data.as_ref().expect("data")["available"][0], "0.1.0");

        assert_eq!(DocsError::InvalidParams(String::new()).code(), -32602);
    }
}
