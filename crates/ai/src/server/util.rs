use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::error::McpError;

pub(super) fn expect_object(params: Option<&Value>) -> Result<Map<String, Value>, McpError> {
    match params {
        None => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(McpError::InvalidParams(
            "params must be an object".to_string(),
        )),
    }
}

pub(super) fn unknown_tool(name: &str) -> McpError {
    McpError::InvalidParams(format!(
        "unknown tool '{name}' (run tools/list to see available tools)"
    ))
}

pub(super) fn tool_text(value: Value, is_error: bool) -> Value {
    let text = match value {
        Value::String(text) => text,
        other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| "null".to_string()),
    };
    let mut result = json!({
        "content": [{ "type": "text", "text": text }]
    });
    if is_error {
        result["isError"] = Value::Bool(true);
    }
    result
}

pub(super) fn to_value<T: Serialize>(value: &T) -> Result<Value, McpError> {
    serde_json::to_value(value).map_err(|error| McpError::Internal(error.to_string()))
}

pub(super) fn to_pretty<T: Serialize>(value: &T) -> Result<String, McpError> {
    serde_json::to_string_pretty(value).map_err(|error| McpError::Internal(error.to_string()))
}
