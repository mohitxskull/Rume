use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::prompts::{self, PromptDef};
use crate::tools::{
    doctor_schema, get_route_schema, list_routes_schema, module_graph_schema,
    openapi_export_schema, refresh_snapshot_schema, run_task_schema, sql_check_schema,
};

use super::mutation::{Mutation, MutationPolicy};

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
        Self::with_mutations(openapi, host_tools, false, &MutationPolicy::read_only())
    }

    /// Builds the catalog for the given capabilities and mutation policy.
    pub fn with_mutations(
        openapi: bool,
        host_tools: bool,
        refresh_snapshot: bool,
        mutations: &MutationPolicy,
    ) -> Self {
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
            if refresh_snapshot {
                tools.push(ToolDef::new(
                    "refresh_snapshot",
                    "Reload the project manifest, OpenAPI spec, and configuration from the application without restarting the MCP server.",
                    refresh_snapshot_schema(),
                ));
            }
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
