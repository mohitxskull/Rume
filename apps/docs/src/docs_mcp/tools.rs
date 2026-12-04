//! Tool catalog, argument validation, and dispatch for the docs MCP.

use rume_ai::ToolDef;
use serde_json::{Map, Value, json};

use crate::docs_mcp::error::DocsError;
use crate::docs_mcp::index::{DEFAULT_SEARCH_LIMIT, DocsIndex, MAX_SEARCH_LIMIT, VersionIndex};

/// Every tool this server exposes, with its JSON Schema.
pub fn catalog() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "search_docs".to_string(),
            description: "Search documentation sections, ranked by heading, title, and term frequency. Returns canonical docs paths, heading anchors, and snippets.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search terms." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_SEARCH_LIMIT, "description": "Maximum hits (default 10)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "read_doc".to_string(),
            description: "Read a documentation page, optionally scoped to one heading and its subsections. Long content is paginated; pass `page` to continue.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Docs path or slug, e.g. docs/guides/routing.md or guides/routing." },
                    "heading": { "type": "string", "description": "Heading text or anchor to scope the read." },
                    "page": { "type": "integer", "minimum": 1, "description": "1-based page for long sections." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "list_docs".to_string(),
            description: "List indexed documentation pages with frontmatter metadata, optionally filtered by slug prefix.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prefix": { "type": "string", "description": "Slug prefix such as guides or concepts/modules." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "grep_docs".to_string(),
            description: "Grep documentation lines with optional path filters and context lines.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Literal text to find (case-insensitive)." },
                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Optional docs path or slug prefixes." },
                    "context": { "type": "integer", "minimum": 0, "maximum": 5, "description": "Context lines before and after each match." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "search_source".to_string(),
            description: "Search allowlisted source files, optionally restricted to one crate. Returns crates/...:line locations.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search terms." },
                    "crate": { "type": "string", "description": "Crate name or directory, e.g. rume-http or http." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "required": ["query"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "read_source".to_string(),
            description: "Read a line range from an allowlisted source file with line numbers. Bounded to 30 KB per response.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Repository-relative path, e.g. crates/http/src/lib.rs." },
                    "start": { "type": "integer", "minimum": 1, "description": "First line (1-based, default 1)." },
                    "end": { "type": "integer", "minimum": 1, "description": "Last line (inclusive)." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "list_source".to_string(),
            description: "List indexed source files with crate ownership and line counts, optionally filtered by path prefix.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prefix": { "type": "string", "description": "Path prefix such as crates/http or workbench." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "grep_source".to_string(),
            description: "Grep allowlisted source lines with optional path or crate filters and context lines.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Literal text to find (case-insensitive)." },
                    "paths": { "type": "array", "items": { "type": "string" }, "description": "Optional path prefixes or crate names." },
                    "context": { "type": "integer", "minimum": 0, "maximum": 5, "description": "Context lines before and after each match." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "crate_map".to_string(),
            description: "Return the workspace crate DAG with one-line crate purposes and workspace-internal dependencies.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "additionalProperties": false
            }),
        },
        ToolDef {
            name: "explain_error".to_string(),
            description: "Explain a compiler-style error by searching docs, source, and known rustc hints in one call.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "Compiler output or error message." },
                    "version": { "type": "string", "description": "Rume docs version (defaults to the served version)." }
                },
                "required": ["message"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Dispatches one `tools/call` request.
pub fn call(
    index: &DocsIndex,
    name: &str,
    arguments: &Map<String, Value>,
) -> Result<Value, DocsError> {
    match name {
        "search_docs" => {
            deny_unknown(arguments, &["query", "version", "limit"])?;
            let query = required_string(arguments, "query")?;
            let index = resolve_version(index, arguments)?;
            let limit = optional_usize(arguments, "limit")?
                .unwrap_or(DEFAULT_SEARCH_LIMIT)
                .clamp(1, MAX_SEARCH_LIMIT);
            let results = index.search_docs(&query, limit);
            let mut value = index.response(json!({
                "query": query,
                "limit": limit,
                "total": results.len(),
                "results": results,
            }));
            crate::docs_mcp::index::finish(&mut value, &["results"]);
            value["returned"] = json!(value["results"].as_array().map(Vec::len).unwrap_or(0));
            Ok(value)
        }
        "read_doc" => {
            deny_unknown(arguments, &["path", "heading", "page", "version"])?;
            let path = required_string(arguments, "path")?;
            let index = resolve_version(index, arguments)?;
            let heading = optional_string(arguments, "heading")?;
            let page = optional_usize(arguments, "page")?.unwrap_or(1);
            index.read_doc(&path, heading.as_deref(), page)
        }
        "list_docs" => {
            deny_unknown(arguments, &["prefix", "version"])?;
            let index = resolve_version(index, arguments)?;
            index.list_docs(optional_string(arguments, "prefix")?.as_deref())
        }
        "grep_docs" => {
            deny_unknown(arguments, &["pattern", "paths", "context", "version"])?;
            let pattern = required_string(arguments, "pattern")?;
            let index = resolve_version(index, arguments)?;
            let paths = optional_string_array(arguments, "paths")?;
            let context = optional_usize(arguments, "context")?.unwrap_or(0);
            index.grep_docs(&pattern, &paths, context)
        }
        "search_source" => {
            deny_unknown(arguments, &["query", "crate", "version"])?;
            let query = required_string(arguments, "query")?;
            let index = resolve_version(index, arguments)?;
            let crate_filter = optional_string(arguments, "crate")?;
            let results =
                index.search_source(&query, crate_filter.as_deref(), DEFAULT_SEARCH_LIMIT);
            let mut value = index.response(json!({
                "query": query,
                "crate": crate_filter,
                "limit": DEFAULT_SEARCH_LIMIT,
                "total": results.len(),
                "results": results,
            }));
            crate::docs_mcp::index::finish(&mut value, &["results"]);
            value["returned"] = json!(value["results"].as_array().map(Vec::len).unwrap_or(0));
            Ok(value)
        }
        "read_source" => {
            deny_unknown(arguments, &["path", "start", "end", "version"])?;
            let path = required_string(arguments, "path")?;
            let index = resolve_version(index, arguments)?;
            let start = optional_usize(arguments, "start")?;
            let end = optional_usize(arguments, "end")?;
            index.read_source(&path, start, end)
        }
        "list_source" => {
            deny_unknown(arguments, &["prefix", "version"])?;
            let index = resolve_version(index, arguments)?;
            index.list_source(optional_string(arguments, "prefix")?.as_deref())
        }
        "grep_source" => {
            deny_unknown(arguments, &["pattern", "paths", "context", "version"])?;
            let pattern = required_string(arguments, "pattern")?;
            let index = resolve_version(index, arguments)?;
            let paths = optional_string_array(arguments, "paths")?;
            let context = optional_usize(arguments, "context")?.unwrap_or(0);
            index.grep_source(&pattern, &paths, context)
        }
        "crate_map" => {
            deny_unknown(arguments, &["version"])?;
            let index = resolve_version(index, arguments)?;
            Ok(index.crate_map())
        }
        "explain_error" => {
            deny_unknown(arguments, &["message", "version"])?;
            let message = required_string(arguments, "message")?;
            let index = resolve_version(index, arguments)?;
            index.explain_error(&message)
        }
        other => Err(DocsError::InvalidParams(format!(
            "unknown tool '{other}' (run tools/list to see available tools)"
        ))),
    }
}

fn resolve_version<'a>(
    index: &'a DocsIndex,
    arguments: &Map<String, Value>,
) -> Result<&'a VersionIndex, DocsError> {
    index.resolve(optional_string(arguments, "version")?.as_deref())
}

/// Rejects arguments not declared by a tool schema.
pub(crate) fn deny_unknown(params: &Map<String, Value>, allowed: &[&str]) -> Result<(), DocsError> {
    if let Some(key) = params.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(DocsError::InvalidParams(format!(
            "unknown argument '{key}' (expected one of: {})",
            if allowed.is_empty() {
                "none".to_string()
            } else {
                allowed.join(", ")
            }
        )));
    }
    Ok(())
}

pub(crate) fn required_string(params: &Map<String, Value>, key: &str) -> Result<String, DocsError> {
    match params.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(Value::String(_)) => Err(DocsError::InvalidParams(format!(
            "'{key}' must not be empty"
        ))),
        Some(_) => Err(DocsError::InvalidParams(format!(
            "'{key}' must be a string"
        ))),
        None => Err(DocsError::InvalidParams(format!("missing '{key}'"))),
    }
}

fn optional_string(params: &Map<String, Value>, key: &str) -> Result<Option<String>, DocsError> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(Value::String(_)) => Err(DocsError::InvalidParams(format!(
            "'{key}' must not be empty"
        ))),
        Some(_) => Err(DocsError::InvalidParams(format!(
            "'{key}' must be a string"
        ))),
    }
}

fn optional_usize(params: &Map<String, Value>, key: &str) -> Result<Option<usize>, DocsError> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
            .map(Some)
            .ok_or_else(|| {
                DocsError::InvalidParams(format!("'{key}' must be a non-negative integer"))
            }),
        Some(_) => Err(DocsError::InvalidParams(format!(
            "'{key}' must be an integer"
        ))),
    }
}

fn optional_string_array(params: &Map<String, Value>, key: &str) -> Result<Vec<String>, DocsError> {
    match params.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    DocsError::InvalidParams(format!("'{key}' must contain only strings"))
                })
            })
            .collect(),
        Some(_) => Err(DocsError::InvalidParams(format!(
            "'{key}' must be an array of strings"
        ))),
    }
}
