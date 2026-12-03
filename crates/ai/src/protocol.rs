//! JSON-RPC 2.0 envelopes and MCP version negotiation constants.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::McpError;

/// Latest MCP protocol version this server implements.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// MCP protocol versions this server can speak, oldest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

/// JSON-RPC request identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    /// Integer identifier.
    Number(i64),
    /// String identifier.
    String(String),
    /// Explicit null identifier.
    Null,
}

impl Id {
    /// Parses an identifier from a JSON value.
    pub fn from_value(value: &Value) -> Result<Self, McpError> {
        match value {
            Value::Number(number) => number
                .as_i64()
                .map(Self::Number)
                .ok_or_else(|| McpError::InvalidRequest("'id' must be an integer".to_string())),
            Value::String(text) => Ok(Self::String(text.clone())),
            Value::Null => Ok(Self::Null),
            _ => Err(McpError::InvalidRequest(
                "'id' must be a string, integer, or null".to_string(),
            )),
        }
    }
}

/// A validated JSON-RPC request or notification.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// `None` for notifications, which never receive a response.
    pub id: Option<Id>,
    /// RPC method name.
    pub method: String,
    /// Structured parameters, when present.
    pub params: Option<Value>,
}

impl Request {
    /// Validates one JSON value as a JSON-RPC 2.0 request.
    pub fn from_value(value: &Value) -> Result<Self, McpError> {
        let object = value
            .as_object()
            .ok_or_else(|| McpError::InvalidRequest("request must be a JSON object".to_string()))?;

        match object.get("jsonrpc") {
            Some(Value::String(version)) if version == "2.0" => {}
            Some(Value::String(version)) => {
                return Err(McpError::InvalidRequest(format!(
                    "unsupported jsonrpc version '{version}' (expected \"2.0\")"
                )));
            }
            Some(_) => {
                return Err(McpError::InvalidRequest(
                    "'jsonrpc' must be the string \"2.0\"".to_string(),
                ));
            }
            None => {
                return Err(McpError::InvalidRequest(
                    "missing 'jsonrpc' field".to_string(),
                ));
            }
        }

        let method = match object.get("method") {
            Some(Value::String(method)) if !method.is_empty() => method.clone(),
            Some(_) => {
                return Err(McpError::InvalidRequest(
                    "'method' must be a non-empty string".to_string(),
                ));
            }
            None => {
                return Err(McpError::InvalidRequest(
                    "missing 'method' field".to_string(),
                ));
            }
        };

        let id = match object.get("id") {
            None => None,
            Some(value) => Some(Id::from_value(value)?),
        };

        let params = match object.get("params") {
            None => None,
            Some(value @ Value::Object(_)) => Some(value.clone()),
            Some(value @ Value::Array(_)) => Some(value.clone()),
            Some(_) => {
                return Err(McpError::InvalidRequest(
                    "'params' must be an object or array".to_string(),
                ));
            }
        };

        Ok(Self { id, method, params })
    }

    /// Returns params as an object, treating absent params as `{}`.
    pub fn object_params(&self) -> Result<Map<String, Value>, McpError> {
        match &self.params {
            None => Ok(Map::new()),
            Some(Value::Object(map)) => Ok(map.clone()),
            Some(_) => Err(McpError::InvalidParams(
                "params must be an object".to_string(),
            )),
        }
    }

    /// Whether this request is a notification.
    pub fn is_notification(&self) -> bool {
        self.id.is_none()
    }
}

/// Best-effort identifier extraction for error responses to malformed requests.
pub fn extract_id(value: &Value) -> Id {
    value
        .get("id")
        .and_then(|id| Id::from_value(id).ok())
        .unwrap_or(Id::Null)
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    /// Stable numeric code.
    pub code: i64,
    /// Human-readable message.
    pub message: String,
    /// Optional structured details (`data.help` is always set by this server).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    /// Builds the wire error for an [`McpError`].
    pub fn from_mcp(error: &McpError) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
            data: Some(json!({ "help": error.help() })),
        }
    }
}

/// A JSON-RPC response, either a result or an error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    /// Always `"2.0"`.
    pub jsonrpc: String,
    /// Echo of the request identifier.
    pub id: Id,
    /// Successful result payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Error payload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    /// Builds a successful response.
    pub fn success(id: Id, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Builds an error response.
    pub fn failure(id: Id, error: &McpError) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(RpcError::from_mcp(error)),
        }
    }

    /// Serializes the response to a JSON value.
    pub fn into_value(self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_request_and_notification() {
        let request = Request::from_value(&json!({
            "jsonrpc": "2.0",
            "id": "abc",
            "method": "tools/list",
            "params": {}
        }))
        .expect("valid request");
        assert_eq!(request.id, Some(Id::String("abc".to_string())));
        assert_eq!(request.method, "tools/list");
        assert!(!request.is_notification());

        let notification = Request::from_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .expect("valid notification");
        assert!(notification.is_notification());
    }

    #[test]
    fn rejects_invalid_envelopes() {
        for value in [
            json!(null),
            json!({"id": 1, "method": "ping"}),
            json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 1}),
            json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": "nope"}),
        ] {
            assert!(Request::from_value(&value).is_err(), "must reject {value}");
        }
    }

    #[test]
    fn extracts_id_from_malformed_request() {
        assert_eq!(extract_id(&json!({"id": 7})), Id::Number(7));
        assert_eq!(extract_id(&json!({"id": "x"})), Id::String("x".to_string()));
        assert_eq!(extract_id(&json!({})), Id::Null);
        assert_eq!(extract_id(&json!({"id": true})), Id::Null);
    }
}
