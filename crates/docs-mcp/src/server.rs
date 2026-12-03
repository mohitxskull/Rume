//! Newline-delimited JSON-RPC 2.0 framing for the docs MCP.

use rume_ai::{
    Id, McpError, PROTOCOL_VERSION, Request, Response, SUPPORTED_PROTOCOL_VERSIONS, ToolDef,
};
use serde_json::{Map, Value, json};

use crate::error::DocsError;
use crate::index::{DocsIndex, MAX_RESPONSE_BYTES};
use crate::tools;

/// A read-only MCP server over one [`DocsIndex`].
pub struct DocsMcpServer {
    index: DocsIndex,
}

impl DocsMcpServer {
    /// Creates a server over an already-built index.
    pub fn new(index: DocsIndex) -> Self {
        Self { index }
    }

    /// The index this server answers from.
    pub fn index(&self) -> &DocsIndex {
        &self.index
    }

    /// The tool catalog advertised by `tools/list`.
    pub fn tools(&self) -> Vec<ToolDef> {
        tools::catalog()
    }

    /// Handles one newline-delimited JSON-RPC message.
    ///
    /// Returns `None` for notifications and batches made only of
    /// notifications.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                return Some(
                    Response::failure(Id::Null, &McpError::Parse(error.to_string()))
                        .into_value()
                        .to_string(),
                );
            }
        };
        self.handle_value(value)
            .await
            .map(|response| response.to_string())
    }

    /// Handles one parsed JSON-RPC message (object or batch).
    pub async fn handle_value(&self, value: Value) -> Option<Value> {
        match value {
            Value::Array(items) => {
                if items.is_empty() {
                    return Some(
                        Response::failure(
                            Id::Null,
                            &McpError::InvalidRequest("empty batch".to_string()),
                        )
                        .into_value(),
                    );
                }
                let mut responses = Vec::new();
                for item in items {
                    if let Some(response) = self.handle_single(item) {
                        responses.push(response);
                    }
                }
                if responses.is_empty() {
                    None
                } else {
                    Some(Value::Array(responses))
                }
            }
            other => self.handle_single(other),
        }
    }

    fn handle_single(&self, value: Value) -> Option<Value> {
        let request = match Request::from_value(&value) {
            Ok(request) => request,
            Err(error) => {
                return Some(Response::failure(extract_id(&value), &error).into_value());
            }
        };
        let id = request.id.clone()?;

        match request.method.as_str() {
            "initialize" => match self.initialize(request.params.as_ref()) {
                Ok(result) => Some(Response::success(id, result).into_value()),
                Err(error) => Some(Response::failure(id, &error).into_value()),
            },
            "ping" => Some(Response::success(id, json!({})).into_value()),
            "tools/list" => {
                Some(Response::success(id, json!({ "tools": self.tools() })).into_value())
            }
            "tools/call" => match self.call_tool(request.params.as_ref()) {
                Ok(result) => Some(Response::success(id, result).into_value()),
                Err(error) => Some(
                    Response {
                        jsonrpc: "2.0".to_string(),
                        id,
                        result: None,
                        error: Some(error.to_rpc_error(&self.index.version, &self.index.sha)),
                    }
                    .into_value(),
                ),
            },
            other => Some(
                Response::failure(id, &McpError::MethodNotFound(other.to_string())).into_value(),
            ),
        }
    }

    fn initialize(&self, params: Option<&Value>) -> Result<Value, McpError> {
        let requested = match params {
            None => None,
            Some(Value::Object(map)) => match map.get("protocolVersion") {
                None => None,
                Some(Value::String(version)) => Some(version.clone()),
                Some(_) => {
                    return Err(McpError::InvalidParams(
                        "'protocolVersion' must be a string".to_string(),
                    ));
                }
            },
            Some(_) => {
                return Err(McpError::InvalidParams(
                    "initialize params must be an object".to_string(),
                ));
            }
        };
        let protocol_version = requested
            .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(&version.as_str()))
            .unwrap_or_else(|| PROTOCOL_VERSION.to_string());

        Ok(json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "rume-docs-mcp",
                "version": self.index.version
            },
            "instructions": "Read-only MCP server for Rume documentation and source. Every response is bounded to 30 KB and carries the Rume version and source SHA. Source tools only read allowlisted repository files."
        }))
    }

    fn call_tool(&self, params: Option<&Value>) -> Result<Value, DocsError> {
        let params = match params {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return Err(DocsError::InvalidParams(
                    "params must be an object".to_string(),
                ));
            }
        };
        tools::deny_unknown(&params, &["name", "arguments"])?;
        let name = tools::required_string(&params, "name")?;
        let arguments = match params.get("arguments") {
            None => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(DocsError::InvalidParams(
                    "'arguments' must be an object".to_string(),
                ));
            }
        };

        let value = tools::call(&self.index, &name, &arguments)?;
        let text = serde_json::to_string_pretty(&value)
            .map_err(|error| DocsError::Internal(error.to_string()))?;
        let text = if text.len() > MAX_RESPONSE_BYTES {
            json!({
                "version": self.index.version,
                "sha": self.index.sha,
                "truncated": true,
                "error": "response exceeded the 30 KB cap; narrow the request (smaller limit, range, or page)",
            })
            .to_string()
        } else {
            text
        };
        Ok(json!({
            "content": [{ "type": "text", "text": text }]
        }))
    }
}

fn extract_id(value: &Value) -> Id {
    value
        .get("id")
        .and_then(|id| Id::from_value(id).ok())
        .unwrap_or(Id::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::fixture;

    fn server() -> (tempfile::TempDir, DocsMcpServer) {
        let (dir, index) = fixture();
        (dir, DocsMcpServer::new(index))
    }

    fn call(server: &DocsMcpServer, method: &str, params: Value) -> Value {
        tokio::runtime::Runtime::new()
            .expect("runtime")
            .block_on(server.handle_value(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params
            })))
            .expect("request returns a response")
    }

    fn tool_value(response: &Value) -> Value {
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text");
        serde_json::from_str(text).expect("tool text is JSON")
    }

    #[test]
    fn initialize_negotiates_protocol_and_advertises_tools() {
        let (_dir, server) = server();
        let response = call(
            &server,
            "initialize",
            json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }),
        );
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(response["result"]["serverInfo"]["name"], "rume-docs-mcp");
        assert_eq!(response["result"]["serverInfo"]["version"], "0.1.0");
        assert!(response["result"]["capabilities"]["tools"].is_object());

        let unknown = call(
            &server,
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
        );
        assert_eq!(unknown["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[test]
    fn tools_list_advertises_every_required_tool() {
        let (_dir, server) = server();
        let response = call(&server, "tools/list", json!({}));
        let names: Vec<&str> = response["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("name"))
            .collect();
        assert_eq!(
            names,
            [
                "search_docs",
                "read_doc",
                "list_docs",
                "grep_docs",
                "search_source",
                "read_source",
                "list_source",
                "grep_source",
                "crate_map",
                "explain_error",
            ]
        );
    }

    #[test]
    fn search_docs_and_read_source_round_trip_over_json_rpc() {
        let (_dir, server) = server();
        let search = call(
            &server,
            "tools/call",
            json!({ "name": "search_docs", "arguments": { "query": "RouteSpec", "limit": 3 } }),
        );
        let search = tool_value(&search);
        assert_eq!(search["version"], "0.1.0");
        assert_eq!(search["sha"], "test-sha");
        assert!(!search["results"].as_array().expect("results").is_empty());

        let read = call(
            &server,
            "tools/call",
            json!({ "name": "read_source", "arguments": { "path": "crates/alpha/src/lib.rs", "start": 3, "end": 4 } }),
        );
        let read = tool_value(&read);
        assert_eq!(read["path"], "crates/alpha/src/lib.rs");
        assert_eq!(read["crate"], "rume-alpha");
        assert!(read["content"].as_str().expect("content").contains("3: "));
    }

    #[test]
    fn unknown_version_returns_structured_error() {
        let (_dir, server) = server();
        let response = call(
            &server,
            "tools/call",
            json!({ "name": "search_docs", "arguments": { "query": "routing", "version": "9.9.9" } }),
        );
        assert_eq!(response["error"]["code"], crate::error::VERSION_UNAVAILABLE);
        assert_eq!(response["error"]["data"]["requested"], "9.9.9");
        assert_eq!(response["error"]["data"]["available"][0], "0.1.0");
        assert!(response["error"]["data"]["help"].is_string());
    }

    #[test]
    fn denied_source_path_returns_structured_error() {
        let (_dir, server) = server();
        let response = call(
            &server,
            "tools/call",
            json!({ "name": "read_source", "arguments": { "path": ".env" } }),
        );
        assert_eq!(response["error"]["code"], crate::error::PATH_NOT_ALLOWED);
        assert!(response["error"]["data"]["path"].is_string());
    }

    #[test]
    fn notifications_get_no_response() {
        let (_dir, server) = server();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let response = runtime.block_on(
            server.handle_value(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
        );
        assert!(response.is_none());
    }
}
