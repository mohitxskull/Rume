use serde_json::{Map, Value, json};

use crate::error::McpError;
use crate::prompts;
use crate::protocol::{
    Id, PROTOCOL_VERSION, Request, Response, SUPPORTED_PROTOCOL_VERSIONS, extract_id,
};
use crate::snapshot::ProjectSnapshot;
use crate::tools::{
    GetRouteArgs, ListRoutesArgs, ModuleGraphArgs, OpenApiExportArgs, RunTaskArgs, SqlCheckArgs,
    deny_unknown,
};

use super::catalog::Catalog;
use super::graph::ModuleGraph;
use super::host::HostTools;
use super::mutation::{Mutation, MutationPolicy};
use super::util::{expect_object, to_pretty, to_value, tool_text, unknown_tool};

/// Maximum number of requests accepted in a single JSON-RPC batch.
///
/// Every item is handled in sequence and may touch the filesystem or run a
/// task, so an unbounded batch is a cheap denial-of-service vector.
pub(crate) const MAX_BATCH_SIZE: usize = 100;

/// A read-only-by-default MCP server over one project snapshot.
pub struct McpServer {
    snapshot: ProjectSnapshot,
    host: Option<Box<dyn HostTools>>,
    mutations: MutationPolicy,
}

impl McpServer {
    /// Creates a server with only snapshot-backed tools.
    pub fn new(snapshot: ProjectSnapshot) -> Self {
        Self {
            snapshot,
            host: None,
            mutations: MutationPolicy::read_only(),
        }
    }

    /// Creates a server that also exposes host-provided tools.
    pub fn with_host(snapshot: ProjectSnapshot, host: Box<dyn HostTools>) -> Self {
        Self {
            snapshot,
            host: Some(host),
            mutations: MutationPolicy::read_only(),
        }
    }

    /// Sets the mutation policy, enabling opt-in mutating tools.
    pub fn with_mutations(mut self, mutations: MutationPolicy) -> Self {
        self.mutations = mutations;
        self
    }

    /// The mutation policy in effect.
    pub fn mutations(&self) -> &MutationPolicy {
        &self.mutations
    }

    /// The resources, prompts, and tools this instance exposes.
    pub fn catalog(&self) -> Catalog {
        Catalog::with_mutations(
            self.snapshot.has_openapi(),
            self.host.is_some(),
            &self.mutations,
        )
    }

    /// Handles one newline-delimited JSON-RPC message.
    ///
    /// Returns `None` for notifications and for batches made only of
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
                if items.len() > MAX_BATCH_SIZE {
                    return Some(
                        Response::failure(
                            Id::Null,
                            &McpError::InvalidRequest(format!(
                                "batch too large: {} requests (max {MAX_BATCH_SIZE})",
                                items.len()
                            )),
                        )
                        .into_value(),
                    );
                }
                let mut responses = Vec::new();
                for item in items {
                    if let Some(response) = self.handle_single(item).await {
                        responses.push(response);
                    }
                }
                if responses.is_empty() {
                    None
                } else {
                    Some(Value::Array(responses))
                }
            }
            other => self.handle_single(other).await,
        }
    }

    async fn handle_single(&self, value: Value) -> Option<Value> {
        let request = match Request::from_value(&value) {
            Ok(request) => request,
            Err(error) => {
                return Some(Response::failure(extract_id(&value), &error).into_value());
            }
        };

        let Some(id) = request.id.clone() else {
            // Notifications never receive a response, even when malformed.
            return None;
        };

        match self.dispatch(&request).await {
            Ok(result) => Some(Response::success(id, result).into_value()),
            Err(error) => Some(Response::failure(id, &error).into_value()),
        }
    }

    async fn dispatch(&self, request: &Request) -> Result<Value, McpError> {
        match request.method.as_str() {
            "initialize" => self.initialize(request.params.as_ref()),
            "ping" => Ok(json!({})),
            "resources/list" => Ok(json!({ "resources": self.catalog().resources })),
            "resources/read" => self.read_resource(request.params.as_ref()),
            "prompts/list" => Ok(json!({ "prompts": prompts::catalog() })),
            "prompts/get" => self.get_prompt(request.params.as_ref()),
            "tools/list" => Ok(json!({ "tools": self.catalog().tools })),
            "tools/call" => self.call_tool(request.params.as_ref()).await,
            other => Err(McpError::MethodNotFound(other.to_string())),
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
                "resources": { "subscribe": false, "listChanged": false },
                "prompts": { "listChanged": false },
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "rume-mcp",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "Local MCP server for a Rume project. Resources expose the manifest, modules, routes, config, and OpenAPI; read-only tools answer route, module, SQL, and diagnostic questions; prompts template common module, route, migration, test, debugging, and SQL-review workflows. Mutating tools such as run_task are only available when explicitly allowed."
        }))
    }

    fn read_resource(&self, params: Option<&Value>) -> Result<Value, McpError> {
        let params = expect_object(params)?;
        deny_unknown(&params, &["uri"])?;
        let uri = match params.get("uri") {
            Some(Value::String(uri)) if !uri.is_empty() => uri.clone(),
            Some(_) => {
                return Err(McpError::InvalidParams(
                    "'uri' must be a non-empty string".to_string(),
                ));
            }
            None => {
                return Err(McpError::InvalidParams("missing 'uri'".to_string()));
            }
        };

        let (mime_type, text) = match uri.as_str() {
            "rume://manifest" => ("application/json", to_pretty(&self.snapshot.manifest())?),
            "rume://modules" => (
                "application/json",
                to_pretty(&ModuleGraph::from_manifest(self.snapshot.manifest(), None)?)?,
            ),
            "rume://routes" => (
                "application/json",
                to_pretty(&self.snapshot.manifest().routes)?,
            ),
            "rume://config" => ("application/json", to_pretty(&self.config_resource())?),
            "rume://openapi" => match self.snapshot.openapi() {
                Some(openapi) => ("application/json", to_pretty(openapi)?),
                None => {
                    return Err(McpError::ResourceNotFound(uri));
                }
            },
            _ => return Err(McpError::ResourceNotFound(uri)),
        };

        Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": mime_type,
                "text": text
            }]
        }))
    }

    fn config_resource(&self) -> Value {
        let mut resource = json!({
            "entries": self.snapshot.manifest().config,
            "resolved": Value::Null,
        });
        if let Some(config) = self.snapshot.config() {
            resource["resolved"] = config.clone();
        }
        resource
    }

    fn get_prompt(&self, params: Option<&Value>) -> Result<Value, McpError> {
        let params = expect_object(params)?;
        deny_unknown(&params, &["name", "arguments"])?;
        let name = match params.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name.clone(),
            Some(_) => {
                return Err(McpError::InvalidParams(
                    "'name' must be a non-empty string".to_string(),
                ));
            }
            None => {
                return Err(McpError::InvalidParams("missing 'name'".to_string()));
            }
        };
        let arguments = match params.get("arguments") {
            None => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(McpError::InvalidParams(
                    "'arguments' must be an object".to_string(),
                ));
            }
        };
        prompts::get(&name, &arguments, &self.snapshot)
    }

    async fn call_tool(&self, params: Option<&Value>) -> Result<Value, McpError> {
        let params = expect_object(params)?;
        deny_unknown(&params, &["name", "arguments"])?;
        let name = match params.get("name") {
            Some(Value::String(name)) if !name.is_empty() => name.clone(),
            Some(_) => {
                return Err(McpError::InvalidParams(
                    "'name' must be a non-empty string".to_string(),
                ));
            }
            None => {
                return Err(McpError::InvalidParams("missing 'name'".to_string()));
            }
        };
        let arguments = match params.get("arguments") {
            None => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(McpError::InvalidParams(
                    "'arguments' must be an object".to_string(),
                ));
            }
        };

        match name.as_str() {
            "list_routes" => {
                let args = ListRoutesArgs::parse(&arguments)?;
                Ok(tool_text(self.list_routes(&args), false))
            }
            "get_route" => {
                let args = GetRouteArgs::parse(&arguments)?;
                Ok(tool_text(self.get_route(&args)?, false))
            }
            "module_graph" => {
                let args = ModuleGraphArgs::parse(&arguments)?;
                let graph =
                    ModuleGraph::from_manifest(self.snapshot.manifest(), args.module.as_deref())?;
                Ok(tool_text(to_value(&graph)?, false))
            }
            "openapi_export" => {
                OpenApiExportArgs::parse(&arguments)?;
                match self.snapshot.openapi() {
                    Some(openapi) => Ok(tool_text(openapi.clone(), false)),
                    None => Err(McpError::InvalidParams(
                        "openapi_export is unavailable: no OpenAPI spec was loaded".to_string(),
                    )),
                }
            }
            "sql_check" => match self.host.as_ref() {
                Some(host) => {
                    let args = SqlCheckArgs::parse(&arguments)?;
                    Ok(match host.sql_check(&args).await {
                        Ok(value) => tool_text(value, false),
                        Err(error) => tool_text(Value::String(error), true),
                    })
                }
                None => Err(unknown_tool(&name)),
            },
            "doctor" => match self.host.as_ref() {
                Some(host) => {
                    deny_unknown(&arguments, &[])?;
                    Ok(match host.doctor().await {
                        Ok(value) => tool_text(value, false),
                        Err(error) => tool_text(Value::String(error), true),
                    })
                }
                None => Err(unknown_tool(&name)),
            },
            "run_task" => {
                if !self.mutations.allows(Mutation::RunTask) {
                    return Err(McpError::InvalidParams(format!(
                        "tool '{name}' is disabled; start the server with `--allow {}`",
                        Mutation::RunTask.allow_flag()
                    )));
                }
                match self.host.as_ref() {
                    Some(host) => {
                        let args = RunTaskArgs::parse(&arguments)?;
                        Ok(match host.run_task(&args).await {
                            Ok(value) => tool_text(value, false),
                            Err(error) => tool_text(Value::String(error), true),
                        })
                    }
                    None => Err(unknown_tool(&name)),
                }
            }
            other => Err(unknown_tool(other)),
        }
    }

    fn list_routes(&self, args: &ListRoutesArgs) -> Value {
        let routes: Vec<_> = self
            .snapshot
            .manifest()
            .routes
            .iter()
            .filter(|route| {
                args.method
                    .as_ref()
                    .is_none_or(|method| route.method.eq_ignore_ascii_case(method))
                    && args
                        .module
                        .as_ref()
                        .is_none_or(|module| route.module.as_deref() == Some(module.as_str()))
                    && args
                        .path
                        .as_ref()
                        .is_none_or(|path| route.path.contains(path))
            })
            .collect();

        json!({ "count": routes.len(), "routes": routes })
    }

    fn get_route(&self, args: &GetRouteArgs) -> Result<Value, McpError> {
        let route = self
            .snapshot
            .manifest()
            .routes
            .iter()
            .find(|route| match (&args.name, &args.method, &args.path) {
                (Some(name), _, _) => route.name.as_deref() == Some(name.as_str()),
                (None, Some(method), Some(path)) => {
                    route.method.eq_ignore_ascii_case(method) && &route.path == path
                }
                _ => false,
            })
            .ok_or_else(|| McpError::InvalidParams("route not found".to_string()))?;

        let module = route.module.as_deref().and_then(|name| {
            self.snapshot
                .manifest()
                .modules
                .iter()
                .find(|module| module.name == name)
        });

        Ok(json!({ "route": route, "module": module }))
    }
}
