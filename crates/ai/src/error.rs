//! Stable JSON-RPC/MCP error codes and help text.

use thiserror::Error;

/// JSON-RPC parse error.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC invalid request.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC method not found.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC invalid params.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC internal error.
pub const INTERNAL_ERROR: i64 = -32603;
/// MCP resource not found.
pub const RESOURCE_NOT_FOUND: i64 = -32002;

/// A protocol or tool error carrying a stable JSON-RPC code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpError {
    /// The line was not valid JSON.
    #[error("parse error: {0}")]
    Parse(String),
    /// The JSON was not a valid JSON-RPC 2.0 request.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// The method is not implemented by this server.
    #[error("method not found: {0}")]
    MethodNotFound(String),
    /// The method or tool arguments failed validation.
    #[error("invalid params: {0}")]
    InvalidParams(String),
    /// The requested resource URI is not available.
    #[error("resource not found: {0}")]
    ResourceNotFound(String),
    /// The server failed internally.
    #[error("internal error: {0}")]
    Internal(String),
}

impl McpError {
    /// Stable JSON-RPC error code.
    pub fn code(&self) -> i64 {
        match self {
            Self::Parse(_) => PARSE_ERROR,
            Self::InvalidRequest(_) => INVALID_REQUEST,
            Self::MethodNotFound(_) => METHOD_NOT_FOUND,
            Self::InvalidParams(_) => INVALID_PARAMS,
            Self::ResourceNotFound(_) => RESOURCE_NOT_FOUND,
            Self::Internal(_) => INTERNAL_ERROR,
        }
    }

    /// Actionable help attached to the error as `data.help`.
    pub fn help(&self) -> &'static str {
        match self {
            Self::Parse(_) => "Send exactly one JSON-RPC 2.0 object per line.",
            Self::InvalidRequest(_) => {
                "Requests need \"jsonrpc\":\"2.0\", a string \"method\", and an optional \"id\"."
            }
            Self::MethodNotFound(_) => {
                "Supported methods: initialize, ping, resources/list, resources/read, prompts/list, prompts/get, tools/list, tools/call."
            }
            Self::InvalidParams(_) => {
                "Run tools/list, prompts/list, or resources/list to see the accepted arguments and URIs."
            }
            Self::ResourceNotFound(_) => "Run resources/list to see the available resource URIs.",
            Self::Internal(_) => "Check the server diagnostics on stderr and retry.",
        }
    }
}
