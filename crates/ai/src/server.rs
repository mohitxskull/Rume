//! The read-only MCP server over a [`ProjectSnapshot`].

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;

use rume_manifest::Manifest;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::McpError;
use crate::prompts::{self, PromptDef};
use crate::protocol::{
    Id, PROTOCOL_VERSION, Request, Response, SUPPORTED_PROTOCOL_VERSIONS, extract_id,
};
use crate::snapshot::ProjectSnapshot;
use crate::tools::{
    GetRouteArgs, ListRoutesArgs, ModuleGraphArgs, OpenApiExportArgs, RunTaskArgs, SqlCheckArgs,
    deny_unknown, doctor_schema, get_route_schema, list_routes_schema, module_graph_schema,
    openapi_export_schema, run_task_schema, sql_check_schema,
};

/// Future returned by host-provided tools.
pub type HostFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Tools the host application implements outside the snapshot.
///
/// The CLI provides these because SQL linting, diagnostics, and task execution
/// live in `rume-cli`; the MCP server itself never shells out or touches the
/// disk. `run_task` is mutating and is only dispatched when the server was
/// explicitly configured to allow it.
pub trait HostTools: Send + Sync {
    /// Runs SQL validation and linting.
    fn sql_check<'a>(&'a self, args: &'a SqlCheckArgs) -> HostFuture<'a>;
    /// Collects project diagnostics.
    fn doctor(&self) -> HostFuture<'_>;
    /// Executes a registered application task.
    fn run_task<'a>(&'a self, args: &'a RunTaskArgs) -> HostFuture<'a> {
        let _ = args;
        Box::pin(async { Err("run_task is not supported by this host".to_string()) })
    }
}

/// A side-effecting tool that a host may implement.
///
/// Mutations are never advertised or dispatched unless the server was
/// explicitly configured to allow them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mutation {
    /// Execute a registered application task.
    RunTask,
}

impl Mutation {
    /// Every mutation this server knows about.
    pub const ALL: &'static [Self] = &[Self::RunTask];

    /// MCP tool name.
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::RunTask => "run_task",
        }
    }

    /// CLI `--allow` flag name.
    pub fn allow_flag(self) -> &'static str {
        match self {
            Self::RunTask => "run-task",
        }
    }

    /// Parses a `--allow` value, accepting `-` or `_` as the separator.
    pub fn from_flag(value: &str) -> Option<Self> {
        let normalized = value.trim().replace('_', "-");
        Self::ALL
            .iter()
            .copied()
            .find(|mutation| mutation.allow_flag() == normalized)
    }
}

/// The set of mutations a server instance may dispatch.
///
/// The default is read-only: no mutating tool is advertised or callable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MutationPolicy {
    allowed: BTreeSet<Mutation>,
}

impl MutationPolicy {
    /// A policy that allows no mutations.
    pub fn read_only() -> Self {
        Self::default()
    }

    /// Allows one mutation.
    pub fn allow(mut self, mutation: Mutation) -> Self {
        self.allowed.insert(mutation);
        self
    }

    /// Whether `mutation` may be dispatched.
    pub fn allows(&self, mutation: Mutation) -> bool {
        self.allowed.contains(&mutation)
    }

    /// Every allowed mutation, in stable order.
    pub fn allowed(&self) -> impl Iterator<Item = Mutation> + '_ {
        self.allowed.iter().copied()
    }

    /// Builds a policy from repeatable `--allow` values.
    pub fn from_flags<'a, I>(flags: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut policy = Self::read_only();
        for flag in flags {
            let mutation = Mutation::from_flag(flag).ok_or_else(|| {
                format!(
                    "unknown --allow value '{flag}' (available: {})",
                    Mutation::ALL
                        .iter()
                        .map(|mutation| mutation.allow_flag())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            policy.allowed.insert(mutation);
        }
        Ok(policy)
    }
}

/// One MCP resource advertised in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDef {
    /// Stable URI, e.g. `rume://manifest`.
    pub uri: String,
    /// Short machine name.
    pub name: String,
    /// Human description.
    pub description: String,
    /// MIME type of the resource contents.
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

impl ResourceDef {
    fn new(uri: &str, name: &str, description: &str, mime_type: &str) -> Self {
        Self {
            uri: uri.to_string(),
            name: name.to_string(),
            description: description.to_string(),
            mime_type: mime_type.to_string(),
        }
    }
}

/// One MCP tool advertised in the catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
    /// Tool name.
    pub name: String,
    /// Human description.
    pub description: String,
    /// JSON Schema for the `arguments` object.
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

impl ToolDef {
    fn new(name: &str, description: &str, input_schema: Value) -> Self {
        Self {
            name: name.to_string(),
            description: description.to_string(),
            input_schema,
        }
    }
}

/// The resources and tools a server instance actually exposes.
///
/// Capability-negotiated: `openapi_export`/`rume://openapi` appear only when an
/// OpenAPI spec was loaded, `sql_check`/`doctor` only when the host provides
/// them, and mutating tools only when both the host implements them and the
/// server explicitly allows them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    /// Available resources.
    pub resources: Vec<ResourceDef>,
    /// Available prompt templates.
    pub prompts: Vec<PromptDef>,
    /// Available tools.
    pub tools: Vec<ToolDef>,
}

impl Catalog {
    /// Builds the read-only catalog for the given capabilities.
    pub fn new(openapi: bool, host_tools: bool) -> Self {
        Self::with_mutations(openapi, host_tools, &MutationPolicy::read_only())
    }

    /// Builds the catalog for the given capabilities and mutation policy.
    pub fn with_mutations(openapi: bool, host_tools: bool, mutations: &MutationPolicy) -> Self {
        let mut resources = vec![
            ResourceDef::new(
                "rume://manifest",
                "manifest",
                "Versioned, redacted application manifest.",
                "application/json",
            ),
            ResourceDef::new(
                "rume://modules",
                "modules",
                "Module dependency graph with routes per module.",
                "application/json",
            ),
            ResourceDef::new(
                "rume://routes",
                "routes",
                "Registered HTTP route registry.",
                "application/json",
            ),
            ResourceDef::new(
                "rume://config",
                "config",
                "Configuration keys, provenance, and redacted values.",
                "application/json",
            ),
        ];
        if openapi {
            resources.push(ResourceDef::new(
                "rume://openapi",
                "openapi",
                "OpenAPI v3.1 JSON specification.",
                "application/json",
            ));
        }

        let mut tools = vec![
            ToolDef::new(
                "list_routes",
                "List manifest routes, optionally filtered by HTTP method, owning module, or path substring.",
                list_routes_schema(),
            ),
            ToolDef::new(
                "get_route",
                "Get one route by name or by method + path, including its owning module and request schema.",
                get_route_schema(),
            ),
            ToolDef::new(
                "module_graph",
                "Return the module dependency graph (nodes, edges, topological order). Pass `module` to restrict it to that module and its transitive dependencies.",
                module_graph_schema(),
            ),
        ];
        if openapi {
            tools.push(ToolDef::new(
                "openapi_export",
                "Return the application's OpenAPI v3.1 JSON specification.",
                openapi_export_schema(),
            ));
        }
        if host_tools {
            tools.push(ToolDef::new(
                "sql_check",
                "Validate and lint SQL files on disk (syntax, placeholders, and optional production migration-safety rules).",
                sql_check_schema(),
            ));
            tools.push(ToolDef::new(
                "doctor",
                "Run the same project diagnostics as `rume doctor` and return the structured report.",
                doctor_schema(),
            ));
            if mutations.allows(Mutation::RunTask) {
                tools.push(ToolDef::new(
                    "run_task",
                    "Execute a registered application task. Mutating: only available when the server is started with `--allow run-task`; every call is audited on stderr.",
                    run_task_schema(),
                ));
            }
        }

        Self {
            resources,
            prompts: prompts::catalog(),
            tools,
        }
    }
}

/// One module node in the dependency graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleNode {
    /// Module name.
    pub name: String,
    /// Direct dependencies.
    pub dependencies: Vec<String>,
    /// Route names owned by the module.
    pub routes: Vec<String>,
}

/// One dependency edge (`module` depends on `depends_on`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleEdge {
    /// Dependent module.
    pub module: String,
    /// Module it depends on.
    pub depends_on: String,
}

/// The module DAG with dependency-first topological order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleGraph {
    /// Included modules, sorted by name.
    pub nodes: Vec<ModuleNode>,
    /// Dependency edges between included modules.
    pub edges: Vec<ModuleEdge>,
    /// Dependencies before dependents.
    pub topological_order: Vec<String>,
    /// Whether every included module appears in the topological order.
    pub acyclic: bool,
    /// Modules left out of the order because they participate in a cycle.
    pub unresolved: Vec<String>,
}

impl ModuleGraph {
    /// Builds the graph, optionally restricted to `filter` and its transitive
    /// dependencies.
    pub fn from_manifest(manifest: &Manifest, filter: Option<&str>) -> Result<Self, McpError> {
        let by_name: BTreeMap<&str, _> = manifest
            .modules
            .iter()
            .map(|module| (module.name.as_str(), module))
            .collect();

        let included: BTreeSet<String> = match filter {
            Some(name) => {
                if !by_name.contains_key(name) {
                    return Err(McpError::InvalidParams(format!("unknown module '{name}'")));
                }
                let mut included = BTreeSet::new();
                let mut stack = vec![name.to_string()];
                while let Some(current) = stack.pop() {
                    if !included.insert(current.clone()) {
                        continue;
                    }
                    if let Some(module) = by_name.get(current.as_str()) {
                        stack.extend(module.dependencies.iter().cloned());
                    }
                }
                included
            }
            None => manifest
                .modules
                .iter()
                .map(|module| module.name.clone())
                .collect(),
        };

        let nodes: Vec<ModuleNode> = manifest
            .modules
            .iter()
            .filter(|module| included.contains(&module.name))
            .map(|module| ModuleNode {
                name: module.name.clone(),
                dependencies: module
                    .dependencies
                    .iter()
                    .filter(|dependency| included.contains(*dependency))
                    .cloned()
                    .collect(),
                routes: module.routes.clone(),
            })
            .collect();

        let edges: Vec<ModuleEdge> = nodes
            .iter()
            .flat_map(|node| {
                node.dependencies.iter().map(|dependency| ModuleEdge {
                    module: node.name.clone(),
                    depends_on: dependency.clone(),
                })
            })
            .collect();

        let mut indegree: BTreeMap<&str, usize> = nodes
            .iter()
            .map(|node| (node.name.as_str(), node.dependencies.len()))
            .collect();
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for node in &nodes {
            for dependency in &node.dependencies {
                dependents
                    .entry(dependency.as_str())
                    .or_default()
                    .push(node.name.as_str());
            }
        }

        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(name, _)| *name)
            .collect();
        let mut topological_order = Vec::with_capacity(nodes.len());
        while let Some(name) = ready.pop_first() {
            topological_order.push(name.to_string());
            for dependent in dependents.get(name).into_iter().flatten() {
                if let Some(degree) = indegree.get_mut(dependent) {
                    *degree -= 1;
                    if *degree == 0 {
                        ready.insert(dependent);
                    }
                }
            }
        }

        let ordered: BTreeSet<&str> = topological_order.iter().map(String::as_str).collect();
        let unresolved: Vec<String> = nodes
            .iter()
            .map(|node| node.name.clone())
            .filter(|name| !ordered.contains(name.as_str()))
            .collect();

        Ok(Self {
            acyclic: unresolved.is_empty(),
            nodes,
            edges,
            topological_order,
            unresolved,
        })
    }
}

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

fn expect_object(params: Option<&Value>) -> Result<Map<String, Value>, McpError> {
    match params {
        None => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(McpError::InvalidParams(
            "params must be an object".to_string(),
        )),
    }
}

fn unknown_tool(name: &str) -> McpError {
    McpError::InvalidParams(format!(
        "unknown tool '{name}' (run tools/list to see available tools)"
    ))
}

fn tool_text(value: Value, is_error: bool) -> Value {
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

fn to_value<T: Serialize>(value: &T) -> Result<Value, McpError> {
    serde_json::to_value(value).map_err(|error| McpError::Internal(error.to_string()))
}

fn to_pretty<T: Serialize>(value: &T) -> Result<String, McpError> {
    serde_json::to_string_pretty(value).map_err(|error| McpError::Internal(error.to_string()))
}

#[cfg(test)]
mod tests {
    use rume_manifest::{ConfigEntry, ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry};

    use super::*;

    struct StubHost;

    impl HostTools for StubHost {
        fn sql_check<'a>(&'a self, args: &'a SqlCheckArgs) -> HostFuture<'a> {
            Box::pin(async move {
                Ok(json!({
                    "ok": true,
                    "path": args.path,
                    "dialect": args.dialect,
                    "production": args.production,
                }))
            })
        }

        fn doctor(&self) -> HostFuture<'_> {
            Box::pin(async move { Ok(json!({ "all_passed": true, "checks": [] })) })
        }
    }

    struct FailingHost;

    impl HostTools for FailingHost {
        fn sql_check<'a>(&'a self, _args: &'a SqlCheckArgs) -> HostFuture<'a> {
            Box::pin(async move { Err("sql parser exploded".to_string()) })
        }

        fn doctor(&self) -> HostFuture<'_> {
            Box::pin(async move { Err("diagnostics unavailable".to_string()) })
        }
    }

    #[derive(Default)]
    struct RecordingHost {
        calls: std::sync::Arc<std::sync::Mutex<Vec<RunTaskArgs>>>,
    }

    impl HostTools for RecordingHost {
        fn sql_check<'a>(&'a self, _args: &'a SqlCheckArgs) -> HostFuture<'a> {
            Box::pin(async move { Ok(json!({ "ok": true })) })
        }

        fn doctor(&self) -> HostFuture<'_> {
            Box::pin(async move { Ok(json!({ "all_passed": true })) })
        }

        fn run_task<'a>(&'a self, args: &'a RunTaskArgs) -> HostFuture<'a> {
            Box::pin(async move {
                self.calls.lock().expect("calls lock").push(args.clone());
                Ok(json!({ "task": args.name, "success": true }))
            })
        }
    }

    fn manifest() -> Manifest {
        ManifestBuilder::new(ProjectInfo::new("test-app"))
            .module(ModuleEntry::new("catalog"))
            .module(
                ModuleEntry::new("orders")
                    .depends_on("catalog")
                    .with_routes(["orders.index", "orders.create"]),
            )
            .route(
                RouteEntry::new("GET", "/orders")
                    .named("orders.index")
                    .in_module("orders"),
            )
            .route(
                RouteEntry::new("POST", "/orders")
                    .named("orders.create")
                    .in_module("orders"),
            )
            .route(
                RouteEntry::new("GET", "/catalog/items")
                    .named("catalog.items")
                    .in_module("catalog"),
            )
            .config(ConfigEntry::new("database.url").secret().with_source("env"))
            .build()
            .expect("valid manifest")
    }

    fn server() -> McpServer {
        McpServer::new(ProjectSnapshot::new(manifest()))
    }

    async fn call(server: &McpServer, method: &str, params: Value) -> Value {
        server
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params
            }))
            .await
            .expect("request returns a response")
    }

    fn names(values: &Value, field: &str) -> Vec<String> {
        values
            .as_array()
            .expect("array")
            .iter()
            .map(|value| value[field].as_str().expect("string").to_string())
            .collect()
    }

    fn tool_text_value(response: &Value) -> Value {
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text");
        serde_json::from_str(text).expect("tool text is JSON")
    }

    #[tokio::test]
    async fn initialize_handshake_negotiates_protocol_and_capabilities() {
        let response = call(
            &server(),
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }),
        )
        .await;

        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(response["result"]["serverInfo"]["name"], "rume-mcp");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        assert!(response["result"]["capabilities"]["resources"].is_object());
        assert!(response["result"]["capabilities"]["prompts"].is_object());

        let unknown = call(
            &server(),
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
        )
        .await;
        assert_eq!(unknown["result"]["protocolVersion"], PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn tools_list_is_exactly_the_available_catalog() {
        let response = call(&server(), "tools/list", json!({})).await;
        assert_eq!(
            names(&response["result"]["tools"], "name"),
            ["list_routes", "get_route", "module_graph"]
        );

        let full = McpServer::with_host(
            ProjectSnapshot::new(manifest()).with_openapi(json!({ "openapi": "3.1.0" })),
            Box::new(StubHost),
        );
        let response = call(&full, "tools/list", json!({})).await;
        let catalog = names(&response["result"]["tools"], "name");
        assert_eq!(
            catalog,
            [
                "list_routes",
                "get_route",
                "module_graph",
                "openapi_export",
                "sql_check",
                "doctor"
            ]
        );
        for mutating in [
            "run_task",
            "dlq_replay",
            "workflow_retry",
            "workflow_cancel",
        ] {
            assert!(!catalog.iter().any(|name| name == mutating));
        }

        let allowed = McpServer::with_host(
            ProjectSnapshot::new(manifest()),
            Box::new(RecordingHost::default()),
        )
        .with_mutations(MutationPolicy::read_only().allow(Mutation::RunTask));
        let response = call(&allowed, "tools/list", json!({})).await;
        let catalog = names(&response["result"]["tools"], "name");
        assert!(catalog.iter().any(|name| name == "run_task"));
        for unimplemented in ["dlq_replay", "workflow_retry", "workflow_cancel"] {
            assert!(!catalog.iter().any(|name| name == unimplemented));
        }
    }

    #[tokio::test]
    async fn prompts_list_and_get_embed_manifest_and_conventions() {
        let server = server();
        let response = call(&server, "prompts/list", json!({})).await;
        assert_eq!(
            names(&response["result"]["prompts"], "name"),
            [
                "new-module",
                "new-route",
                "add-migration",
                "write-test",
                "debug-500",
                "review-sql"
            ]
        );
        for prompt in response["result"]["prompts"]
            .as_array()
            .expect("prompts array")
        {
            assert!(prompt["description"].is_string());
            assert!(prompt["arguments"].is_array());
        }

        let response = call(
            &server,
            "prompts/get",
            json!({
                "name": "new-route",
                "arguments": { "module": "orders", "path": "/orders/{id}", "method": "POST" }
            }),
        )
        .await;
        assert_eq!(response["result"]["messages"][0]["role"], "user");
        let text = response["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("prompt text");
        assert!(text.contains("orders.index"));
        assert!(text.contains("POST"));
        assert!(text.contains("## Rume conventions"));
        assert!(text.contains("AppError"));
    }

    #[tokio::test]
    async fn prompts_reject_unknown_names_and_invalid_arguments() {
        let server = server();
        for params in [
            json!({}),
            json!({ "name": "nope" }),
            json!({ "name": "new-module" }),
            json!({ "name": "new-module", "arguments": { "name": "" } }),
            json!({ "name": "new-module", "arguments": { "name": "billing", "extra": "x" } }),
            json!({ "name": "new-module", "arguments": { "name": 5 } }),
            json!({ "name": "new-route", "arguments": { "module": "orders", "path": "orders" } }),
            json!({ "name": "new-route", "arguments": { "module": "orders", "path": "/x", "method": "TRACE" } }),
            json!({ "name": "add-migration", "arguments": { "name": "x", "dialect": "oracle" } }),
        ] {
            let response = call(&server, "prompts/get", params.clone()).await;
            assert_eq!(
                response["error"]["code"], -32602,
                "expected invalid params for {params}, got {response}"
            );
            assert!(response["error"]["data"]["help"].is_string());
        }
    }

    #[tokio::test]
    async fn mutating_tools_require_explicit_allow_and_record_arguments() {
        let host = RecordingHost::default();
        let calls = host.calls.clone();
        let server = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(host));

        let response = call(&server, "tools/list", json!({})).await;
        assert!(
            !names(&response["result"]["tools"], "name")
                .iter()
                .any(|name| name == "run_task")
        );

        let denied = call(
            &server,
            "tools/call",
            json!({ "name": "run_task", "arguments": { "name": "deploy" } }),
        )
        .await;
        assert_eq!(denied["error"]["code"], -32602);
        assert!(
            denied["error"]["message"]
                .as_str()
                .expect("message")
                .contains("--allow run-task")
        );
        assert!(calls.lock().expect("calls lock").is_empty());

        let host = RecordingHost::default();
        let calls = host.calls.clone();
        let allowed = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(host))
            .with_mutations(MutationPolicy::read_only().allow(Mutation::RunTask));
        let response = call(
            &allowed,
            "tools/call",
            json!({ "name": "run_task", "arguments": { "name": "deploy" } }),
        )
        .await;
        assert_eq!(tool_text_value(&response)["task"], "deploy");
        assert_eq!(
            calls.lock().expect("calls lock").as_slice(),
            &[RunTaskArgs {
                name: "deploy".to_string()
            }]
        );

        let bad = call(
            &allowed,
            "tools/call",
            json!({ "name": "run_task", "arguments": { "name": "" } }),
        )
        .await;
        assert_eq!(bad["error"]["code"], -32602);
    }

    #[test]
    fn mutation_policy_parses_repeatable_allow_flags() {
        let policy = MutationPolicy::from_flags(["run-task", "run_task"]).expect("known flags");
        assert!(policy.allows(Mutation::RunTask));
        assert_eq!(policy.allowed().collect::<Vec<_>>(), [Mutation::RunTask]);
        assert!(MutationPolicy::read_only().allowed().next().is_none());
        assert!(MutationPolicy::from_flags(["nope"]).is_err());
    }

    #[tokio::test]
    async fn resources_list_and_read() {
        let with_openapi = McpServer::new(
            ProjectSnapshot::new(manifest())
                .with_openapi(json!({ "openapi": "3.1.0", "paths": {} })),
        );
        let response = call(&with_openapi, "resources/list", json!({})).await;
        assert_eq!(
            names(&response["result"]["resources"], "uri"),
            [
                "rume://manifest",
                "rume://modules",
                "rume://routes",
                "rume://config",
                "rume://openapi"
            ]
        );

        let routes = call(
            &with_openapi,
            "resources/read",
            json!({ "uri": "rume://routes" }),
        )
        .await;
        assert_eq!(
            routes["result"]["contents"][0]["mimeType"],
            "application/json"
        );
        let routes: Value = serde_json::from_str(
            routes["result"]["contents"][0]["text"]
                .as_str()
                .expect("text"),
        )
        .expect("routes JSON");
        assert_eq!(routes.as_array().expect("array").len(), 3);

        let manifest = call(
            &with_openapi,
            "resources/read",
            json!({ "uri": "rume://manifest" }),
        )
        .await;
        let manifest: Value = serde_json::from_str(
            manifest["result"]["contents"][0]["text"]
                .as_str()
                .expect("text"),
        )
        .expect("manifest JSON");
        assert_eq!(manifest["project"]["name"], "test-app");

        let openapi = call(
            &with_openapi,
            "resources/read",
            json!({ "uri": "rume://openapi" }),
        )
        .await;
        assert!(
            openapi["result"]["contents"][0]["text"]
                .as_str()
                .expect("text")
                .contains("3.1.0")
        );

        let missing = call(
            &with_openapi,
            "resources/read",
            json!({ "uri": "rume://nope" }),
        )
        .await;
        assert_eq!(missing["error"]["code"], -32002);
    }

    #[tokio::test]
    async fn config_resource_never_exposes_secret_values() {
        let server = McpServer::new(ProjectSnapshot::new(manifest()).with_config(json!({
            "database": { "url": "postgres://user:hunter2@localhost/db", "pool_size": 5 },
            "stripe_api_key": "sk_live_secret",
            "app": { "name": "demo" }
        })));
        let response = call(&server, "resources/read", json!({ "uri": "rume://config" })).await;
        let text = response["result"]["contents"][0]["text"]
            .as_str()
            .expect("text");
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("sk_live_secret"));
        assert!(text.contains("[redacted]"));
        assert!(text.contains("demo"));
        assert!(text.contains("database.url"));
    }

    #[tokio::test]
    async fn list_routes_filters_by_method_module_and_path() {
        let server = server();
        let all = call(
            &server,
            "tools/call",
            json!({ "name": "list_routes", "arguments": {} }),
        )
        .await;
        assert_eq!(tool_text_value(&all)["count"], 3);

        let by_module = call(
            &server,
            "tools/call",
            json!({ "name": "list_routes", "arguments": { "module": "orders" } }),
        )
        .await;
        let by_module = tool_text_value(&by_module);
        assert_eq!(by_module["count"], 2);

        let by_method = call(
            &server,
            "tools/call",
            json!({ "name": "list_routes", "arguments": { "method": "get", "path": "/catalog" } }),
        )
        .await;
        assert_eq!(tool_text_value(&by_method)["count"], 1);
    }

    #[tokio::test]
    async fn get_route_by_name_and_by_method_path() {
        let server = server();
        let by_name = call(
            &server,
            "tools/call",
            json!({ "name": "get_route", "arguments": { "name": "orders.index" } }),
        )
        .await;
        let by_name = tool_text_value(&by_name);
        assert_eq!(by_name["route"]["path"], "/orders");
        assert_eq!(by_name["module"]["name"], "orders");

        let by_path = call(
            &server,
            "tools/call",
            json!({ "name": "get_route", "arguments": { "method": "POST", "path": "/orders" } }),
        )
        .await;
        assert_eq!(tool_text_value(&by_path)["route"]["name"], "orders.create");
    }

    #[tokio::test]
    async fn module_graph_is_dependency_first_and_filterable() {
        let server = server();
        let response = call(
            &server,
            "tools/call",
            json!({ "name": "module_graph", "arguments": {} }),
        )
        .await;
        let graph = tool_text_value(&response);
        assert_eq!(graph["topological_order"], json!(["catalog", "orders"]));
        assert_eq!(graph["acyclic"], true);
        assert_eq!(graph["edges"].as_array().expect("edges").len(), 1);

        let filtered = call(
            &server,
            "tools/call",
            json!({ "name": "module_graph", "arguments": { "module": "orders" } }),
        )
        .await;
        let filtered = tool_text_value(&filtered);
        assert_eq!(filtered["nodes"].as_array().expect("nodes").len(), 2);

        let unknown = call(
            &server,
            "tools/call",
            json!({ "name": "module_graph", "arguments": { "module": "missing" } }),
        )
        .await;
        assert_eq!(unknown["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn host_tools_dispatch_and_mark_execution_errors() {
        let server = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(StubHost));
        let sql = call(
            &server,
            "tools/call",
            json!({
                "name": "sql_check",
                "arguments": { "path": "sql", "dialect": "postgres", "production": true }
            }),
        )
        .await;
        let sql = tool_text_value(&sql);
        assert_eq!(sql["dialect"], "postgres");
        assert_eq!(sql["production"], true);

        let doctor = call(
            &server,
            "tools/call",
            json!({ "name": "doctor", "arguments": {} }),
        )
        .await;
        assert_eq!(tool_text_value(&doctor)["all_passed"], true);

        let failing = McpServer::with_host(ProjectSnapshot::new(manifest()), Box::new(FailingHost));
        let failed = call(
            &failing,
            "tools/call",
            json!({ "name": "sql_check", "arguments": {} }),
        )
        .await;
        assert_eq!(failed["result"]["isError"], true);
        assert!(
            failed["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("sql parser exploded")
        );
    }

    #[tokio::test]
    async fn unknown_method_and_tool_are_rejected() {
        let server = server();
        let method = call(&server, "sampling/createMessage", json!({})).await;
        assert_eq!(method["error"]["code"], -32601);
        assert!(method["error"]["data"]["help"].is_string());

        let tool = call(
            &server,
            "tools/call",
            json!({ "name": "run_task", "arguments": { "name": "deploy" } }),
        )
        .await;
        assert_eq!(tool["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn invalid_params_are_rejected() {
        let server = server();
        for params in [
            json!({}),
            json!({ "name": "list_routes", "arguments": { "method": 5 } }),
            json!({ "name": "list_routes", "arguments": { "unknown": true } }),
            json!({ "name": "get_route", "arguments": {} }),
            json!({ "name": "get_route", "arguments": { "name": "x", "method": "GET" } }),
            json!({ "name": "sql_check", "arguments": {} }),
        ] {
            let response = call(&server, "tools/call", params.clone()).await;
            assert_eq!(
                response["error"]["code"], -32602,
                "expected invalid params for {params}, got {response}"
            );
        }

        let missing_uri = call(&server, "resources/read", json!({})).await;
        assert_eq!(missing_uri["error"]["code"], -32602);

        let bad_initialize = call(&server, "initialize", json!({ "protocolVersion": 5 })).await;
        assert_eq!(bad_initialize["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn malformed_json_rpc_returns_stable_errors() {
        let server = server();

        let parse = server
            .handle_line("this is not json")
            .await
            .expect("response");
        let parse: Value = serde_json::from_str(&parse).expect("JSON");
        assert_eq!(parse["jsonrpc"], "2.0");
        assert_eq!(parse["id"], Value::Null);
        assert_eq!(parse["error"]["code"], -32700);

        let missing_method = server
            .handle_line(r#"{"jsonrpc":"2.0","id":"abc"}"#)
            .await
            .expect("response");
        let missing_method: Value = serde_json::from_str(&missing_method).expect("JSON");
        assert_eq!(missing_method["error"]["code"], -32600);
        assert_eq!(missing_method["id"], "abc");

        let wrong_version = server
            .handle_line(r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)
            .await
            .expect("response");
        let wrong_version: Value = serde_json::from_str(&wrong_version).expect("JSON");
        assert_eq!(wrong_version["error"]["code"], -32600);

        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"nope"}"#)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn batches_mix_calls_and_notifications() {
        let server = server();
        let response = server
            .handle_value(json!([
                { "jsonrpc": "2.0", "id": 1, "method": "ping" },
                { "jsonrpc": "2.0", "method": "notifications/initialized" }
            ]))
            .await
            .expect("batch response");
        let responses = response.as_array().expect("array");
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["result"], json!({}));

        let empty = server
            .handle_value(json!([]))
            .await
            .expect("error response");
        assert_eq!(empty["error"]["code"], -32600);
    }
}
