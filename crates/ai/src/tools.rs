//! Tool argument parsing and JSON schemas for the MCP catalog.

use rume_foundation::SqlDialect;
use serde_json::{Map, Value, json};

use crate::error::McpError;

/// Arguments for `list_routes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListRoutesArgs {
    /// HTTP method filter (case-insensitive).
    pub method: Option<String>,
    /// Owning module filter.
    pub module: Option<String>,
    /// Case-sensitive path substring filter.
    pub path: Option<String>,
}

impl ListRoutesArgs {
    /// Parses and validates `arguments`.
    pub fn parse(params: &Map<String, Value>) -> Result<Self, McpError> {
        deny_unknown(params, &["method", "module", "path"])?;
        Ok(Self {
            method: optional_string(params, "method")?,
            module: optional_string(params, "module")?,
            path: optional_string(params, "path")?,
        })
    }
}

/// Arguments for `get_route`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetRouteArgs {
    /// Route name selector.
    pub name: Option<String>,
    /// HTTP method selector (with `path`).
    pub method: Option<String>,
    /// Route path selector (with `method`).
    pub path: Option<String>,
}

impl GetRouteArgs {
    /// Parses and validates `arguments`.
    pub fn parse(params: &Map<String, Value>) -> Result<Self, McpError> {
        deny_unknown(params, &["name", "method", "path"])?;
        let args = Self {
            name: optional_string(params, "name")?,
            method: optional_string(params, "method")?,
            path: optional_string(params, "path")?,
        };
        match (&args.name, &args.method, &args.path) {
            (Some(_), None, None) => Ok(args),
            (Some(_), _, _) => Err(McpError::InvalidParams(
                "pass either 'name' or 'method' + 'path', not both".to_string(),
            )),
            (None, Some(_), Some(_)) => Ok(args),
            (None, _, _) => Err(McpError::InvalidParams(
                "get_route requires 'name' or both 'method' and 'path'".to_string(),
            )),
        }
    }
}

/// Arguments for `module_graph`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleGraphArgs {
    /// Restricts the graph to this module and its transitive dependencies.
    pub module: Option<String>,
}

impl ModuleGraphArgs {
    /// Parses and validates `arguments`.
    pub fn parse(params: &Map<String, Value>) -> Result<Self, McpError> {
        deny_unknown(params, &["module"])?;
        Ok(Self {
            module: optional_string(params, "module")?,
        })
    }
}

/// Arguments for `openapi_export`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenApiExportArgs {
    /// Output format; only `json` is supported.
    pub format: Option<String>,
}

impl OpenApiExportArgs {
    /// Parses and validates `arguments`.
    pub fn parse(params: &Map<String, Value>) -> Result<Self, McpError> {
        deny_unknown(params, &["format"])?;
        let format = optional_string(params, "format")?;
        if let Some(format) = &format
            && format != "json"
        {
            return Err(McpError::InvalidParams(format!(
                "unsupported format '{format}' (only 'json' is available)"
            )));
        }
        Ok(Self { format })
    }
}

/// Arguments for `sql_check`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqlCheckArgs {
    /// SQL file or directory (host defaults when absent).
    pub path: Option<String>,
    /// Target dialect: `postgres`, `mysql`, or `sqlite`.
    pub dialect: Option<String>,
    /// Include migration-safety lint warnings, not just errors.
    pub production: Option<bool>,
}

impl SqlCheckArgs {
    /// Parses and validates `arguments`.
    pub fn parse(params: &Map<String, Value>) -> Result<Self, McpError> {
        deny_unknown(params, &["path", "dialect", "production"])?;
        let dialect = optional_string(params, "dialect")?;
        if let Some(dialect) = &dialect
            && dialect.parse::<SqlDialect>().is_err()
        {
            return Err(McpError::InvalidParams(format!(
                "unsupported dialect '{dialect}' (expected postgres, mysql, or sqlite)"
            )));
        }
        Ok(Self {
            path: optional_string(params, "path")?,
            dialect,
            production: optional_bool(params, "production")?,
        })
    }
}

/// Arguments for the opt-in mutating `run_task` tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTaskArgs {
    /// Registered task name to execute.
    pub name: String,
}

impl RunTaskArgs {
    /// Parses and validates `arguments`.
    pub fn parse(params: &Map<String, Value>) -> Result<Self, McpError> {
        deny_unknown(params, &["name"])?;
        Ok(Self {
            name: required_string(params, "name")?,
        })
    }
}

pub(crate) fn deny_unknown(params: &Map<String, Value>, allowed: &[&str]) -> Result<(), McpError> {
    if let Some(key) = params.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(McpError::InvalidParams(format!(
            "unknown argument '{key}' (expected one of: {})",
            allowed.join(", ")
        )));
    }
    Ok(())
}

pub(crate) fn optional_string(
    params: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, McpError> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(Value::String(_)) => Err(McpError::InvalidParams(format!(
            "'{key}' must not be empty"
        ))),
        Some(_) => Err(McpError::InvalidParams(format!("'{key}' must be a string"))),
    }
}

pub(crate) fn optional_bool(
    params: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, McpError> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(McpError::InvalidParams(format!(
            "'{key}' must be a boolean"
        ))),
    }
}

pub(crate) fn required_string(params: &Map<String, Value>, key: &str) -> Result<String, McpError> {
    match params.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(McpError::InvalidParams(format!(
            "'{key}' must not be empty"
        ))),
        Some(_) => Err(McpError::InvalidParams(format!("'{key}' must be a string"))),
        None => Err(McpError::InvalidParams(format!("missing '{key}'"))),
    }
}

pub(crate) fn list_routes_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "method": { "type": "string", "description": "HTTP method filter (case-insensitive)." },
            "module": { "type": "string", "description": "Owning module filter." },
            "path": { "type": "string", "description": "Case-sensitive path substring filter." }
        },
        "additionalProperties": false
    })
}

pub(crate) fn get_route_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "Route name selector." },
            "method": { "type": "string", "description": "HTTP method selector (use with 'path')." },
            "path": { "type": "string", "description": "Route path selector (use with 'method')." }
        },
        "additionalProperties": false
    })
}

pub(crate) fn module_graph_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "module": {
                "type": "string",
                "description": "Restrict the graph to this module and its transitive dependencies."
            }
        },
        "additionalProperties": false
    })
}

pub(crate) fn openapi_export_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "format": { "type": "string", "enum": ["json"], "description": "Output format (only json)." }
        },
        "additionalProperties": false
    })
}

pub(crate) fn sql_check_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "SQL file or directory (defaults to ./sql, then ./migrations)." },
            "dialect": { "type": "string", "enum": ["postgres", "mysql", "sqlite"], "description": "Target SQL dialect (inferred from the path when omitted)." },
            "production": { "type": "boolean", "description": "Include migration-safety lint warnings, not just errors." }
        },
        "additionalProperties": false
    })
}

pub(crate) fn doctor_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub(crate) fn refresh_snapshot_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub(crate) fn run_task_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "Registered task name to execute." }
        },
        "required": ["name"],
        "additionalProperties": false
    })
}
