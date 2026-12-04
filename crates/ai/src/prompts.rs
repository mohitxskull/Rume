//! Built-in MCP prompt templates that pair project context with Rume conventions.

use std::collections::BTreeMap;

use rume_foundation::SqlDialect;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::McpError;
use crate::snapshot::ProjectSnapshot;

/// One argument accepted by an MCP prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptArgument {
    /// Argument name as sent in `prompts/get`.
    pub name: String,
    /// Human description shown to clients.
    pub description: String,
    /// Whether `prompts/get` must provide it.
    pub required: bool,
}

/// One MCP prompt advertised by `prompts/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDef {
    /// Stable prompt name.
    pub name: String,
    /// Human description.
    pub description: String,
    /// Accepted arguments, in display order.
    pub arguments: Vec<PromptArgument>,
}

#[derive(Clone, Copy)]
enum ArgKind {
    Text,
    Identifier,
    RoutePath,
    Enum(&'static [&'static str]),
    Boolean,
}

#[derive(Clone, Copy)]
struct ArgSpec {
    name: &'static str,
    description: &'static str,
    required: bool,
    kind: ArgKind,
}

#[derive(Clone, Copy)]
struct PromptSpec {
    name: &'static str,
    description: &'static str,
    arguments: &'static [ArgSpec],
    sections: &'static [&'static str],
}

const HTTP_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
const DIALECTS: &[&str] = &["postgres", "mysql", "sqlite"];
const TEST_KINDS: &[&str] = &["route", "module", "task"];

const NEW_MODULE_ARGS: &[ArgSpec] = &[
    ArgSpec {
        name: "name",
        description: "Module name in snake_case, for example `billing`.",
        required: true,
        kind: ArgKind::Identifier,
    },
    ArgSpec {
        name: "depends_on",
        description: "Comma-separated module names this module depends on.",
        required: false,
        kind: ArgKind::Text,
    },
];

const NEW_ROUTE_ARGS: &[ArgSpec] = &[
    ArgSpec {
        name: "module",
        description: "Owning module name, for example `orders`.",
        required: true,
        kind: ArgKind::Identifier,
    },
    ArgSpec {
        name: "path",
        description: "Route path template starting with `/`, for example `/orders/{id}`.",
        required: true,
        kind: ArgKind::RoutePath,
    },
    ArgSpec {
        name: "method",
        description: "HTTP method: GET, POST, PUT, PATCH, DELETE, HEAD, or OPTIONS (default GET).",
        required: false,
        kind: ArgKind::Enum(HTTP_METHODS),
    },
    ArgSpec {
        name: "handler",
        description: "Optional handler function name.",
        required: false,
        kind: ArgKind::Identifier,
    },
];

const ADD_MIGRATION_ARGS: &[ArgSpec] = &[
    ArgSpec {
        name: "name",
        description: "Migration name in snake_case, for example `create_orders`.",
        required: true,
        kind: ArgKind::Identifier,
    },
    ArgSpec {
        name: "dialect",
        description: "Target SQL dialect: postgres, mysql, or sqlite.",
        required: false,
        kind: ArgKind::Enum(DIALECTS),
    },
];

const WRITE_TEST_ARGS: &[ArgSpec] = &[
    ArgSpec {
        name: "target",
        description: "Route name, module name, or task name to test.",
        required: true,
        kind: ArgKind::Identifier,
    },
    ArgSpec {
        name: "kind",
        description: "What the target is: route, module, or task.",
        required: false,
        kind: ArgKind::Enum(TEST_KINDS),
    },
];

const DEBUG_500_ARGS: &[ArgSpec] = &[
    ArgSpec {
        name: "route",
        description: "Route name or path where the 500 occurred.",
        required: false,
        kind: ArgKind::Text,
    },
    ArgSpec {
        name: "error",
        description: "Observed error text or log line (never paste secrets).",
        required: false,
        kind: ArgKind::Text,
    },
];

const REVIEW_SQL_ARGS: &[ArgSpec] = &[
    ArgSpec {
        name: "path",
        description: "SQL file or directory to review.",
        required: true,
        kind: ArgKind::Text,
    },
    ArgSpec {
        name: "dialect",
        description: "SQL dialect: postgres, mysql, or sqlite.",
        required: false,
        kind: ArgKind::Enum(DIALECTS),
    },
    ArgSpec {
        name: "production",
        description: "Whether to apply migration-safety rules: true or false.",
        required: false,
        kind: ArgKind::Boolean,
    },
];

const PROMPTS: &[PromptSpec] = &[
    PromptSpec {
        name: "new-module",
        description: "Scaffold a Rume module with explicit dependencies, routes, and lifecycle hooks.",
        arguments: NEW_MODULE_ARGS,
        sections: &["modules", "routes"],
    },
    PromptSpec {
        name: "new-route",
        description: "Add an HTTP route to a Rume module using typed extractors and AppError.",
        arguments: NEW_ROUTE_ARGS,
        sections: &["modules", "routes"],
    },
    PromptSpec {
        name: "add-migration",
        description: "Create a reversible SQL migration with dialect-correct placeholders.",
        arguments: ADD_MIGRATION_ARGS,
        sections: &["config", "migrations", "capabilities"],
    },
    PromptSpec {
        name: "write-test",
        description: "Write deterministic tests for a Rume route, module, or task.",
        arguments: WRITE_TEST_ARGS,
        sections: &["modules", "routes", "tasks"],
    },
    PromptSpec {
        name: "debug-500",
        description: "Diagnose a 500 response without leaking internals to clients.",
        arguments: DEBUG_500_ARGS,
        sections: &["routes", "config"],
    },
    PromptSpec {
        name: "review-sql",
        description: "Review SQL for parameterization, dialect correctness, and migration safety.",
        arguments: REVIEW_SQL_ARGS,
        sections: &["config", "migrations"],
    },
];

/// Every built-in prompt, in catalog order.
pub fn catalog() -> Vec<PromptDef> {
    PROMPTS
        .iter()
        .map(|spec| PromptDef {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            arguments: spec
                .arguments
                .iter()
                .map(|argument| PromptArgument {
                    name: argument.name.to_string(),
                    description: argument.description.to_string(),
                    required: argument.required,
                })
                .collect(),
        })
        .collect()
}

/// Renders one prompt with validated arguments and the project's manifest slice.
pub fn get(
    name: &str,
    arguments: &Map<String, Value>,
    snapshot: &ProjectSnapshot,
) -> Result<Value, McpError> {
    let spec = PROMPTS
        .iter()
        .find(|spec| spec.name == name)
        .ok_or_else(|| {
            McpError::InvalidParams(format!(
                "unknown prompt '{name}' (run prompts/list to see available prompts)"
            ))
        })?;
    let arguments = parse_arguments(spec, arguments)?;
    let text = render(spec, &arguments, snapshot);
    Ok(json!({
        "description": spec.description,
        "messages": [{
            "role": "user",
            "content": { "type": "text", "text": text }
        }]
    }))
}

fn parse_arguments(
    spec: &PromptSpec,
    arguments: &Map<String, Value>,
) -> Result<BTreeMap<String, String>, McpError> {
    if let Some(key) = arguments
        .keys()
        .find(|key| !spec.arguments.iter().any(|arg| arg.name == key.as_str()))
    {
        let expected: Vec<&str> = spec.arguments.iter().map(|arg| arg.name).collect();
        return Err(McpError::InvalidParams(format!(
            "unknown argument '{key}' for prompt '{}' (expected one of: {})",
            spec.name,
            expected.join(", ")
        )));
    }

    let mut parsed = BTreeMap::new();
    for argument in spec.arguments {
        match arguments.get(argument.name) {
            None if argument.required => {
                return Err(McpError::InvalidParams(format!(
                    "prompt '{}' requires argument '{}'",
                    spec.name, argument.name
                )));
            }
            None => {}
            Some(Value::String(value)) => {
                let value = value.trim();
                if value.is_empty() {
                    return Err(McpError::InvalidParams(format!(
                        "argument '{}' for prompt '{}' must not be empty",
                        argument.name, spec.name
                    )));
                }
                validate_value(spec.name, argument, value)?;
                parsed.insert(argument.name.to_string(), value.to_string());
            }
            Some(_) => {
                return Err(McpError::InvalidParams(format!(
                    "argument '{}' for prompt '{}' must be a string",
                    argument.name, spec.name
                )));
            }
        }
    }
    Ok(parsed)
}

fn validate_value(prompt: &str, argument: &ArgSpec, value: &str) -> Result<(), McpError> {
    if value.chars().count() > 2048 {
        return Err(McpError::InvalidParams(format!(
            "argument '{}' for prompt '{prompt}' is too long (max 2048 characters)",
            argument.name
        )));
    }
    match argument.kind {
        ArgKind::Text => Ok(()),
        ArgKind::Identifier => {
            if value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            {
                Ok(())
            } else {
                Err(McpError::InvalidParams(format!(
                    "argument '{}' for prompt '{prompt}' must be an identifier (letters, digits, '_', '-', '.', ':')",
                    argument.name
                )))
            }
        }
        ArgKind::RoutePath => {
            if value.starts_with('/') && !value.chars().any(char::is_whitespace) {
                Ok(())
            } else {
                Err(McpError::InvalidParams(format!(
                    "argument '{}' for prompt '{prompt}' must be a route path starting with '/' and contain no whitespace",
                    argument.name
                )))
            }
        }
        ArgKind::Enum(options) => {
            if options.contains(&value) {
                Ok(())
            } else {
                Err(McpError::InvalidParams(format!(
                    "argument '{}' for prompt '{prompt}' must be one of: {}",
                    argument.name,
                    options.join(", ")
                )))
            }
        }
        ArgKind::Boolean => {
            if matches!(value, "true" | "false") {
                Ok(())
            } else {
                Err(McpError::InvalidParams(format!(
                    "argument '{}' for prompt '{prompt}' must be 'true' or 'false'",
                    argument.name
                )))
            }
        }
    }
}

fn render(
    spec: &PromptSpec,
    arguments: &BTreeMap<String, String>,
    snapshot: &ProjectSnapshot,
) -> String {
    let mut text = format!(
        "You are working in the Rume web application `{}` (Rust 2024).\n\n",
        snapshot.manifest().project.name
    );
    text.push_str(&task(spec.name, arguments));
    text.push_str("\n## Project manifest slice\n\n```json\n");
    text.push_str(&manifest_slice(snapshot, spec.sections));
    text.push_str("\n```\n\n");
    text.push_str(CONVENTIONS);
    text
}

fn arg<'a>(arguments: &'a BTreeMap<String, String>, name: &str) -> &'a str {
    arguments.get(name).map(String::as_str).unwrap_or("")
}

fn task(name: &str, arguments: &BTreeMap<String, String>) -> String {
    match name {
        "new-module" => {
            let module = arg(arguments, "name");
            let dependencies = arguments
                .get("depends_on")
                .map(|value| {
                    let names: Vec<&str> = value
                        .split(',')
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .collect();
                    if names.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " depending on {}",
                            names
                                .iter()
                                .map(|name| format!("`{name}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    }
                })
                .unwrap_or_default();
            format!(
                "\
## Task

Create a new Rume module named `{module}`{dependencies}.

Requirements:
- Implement `rume::module::Module` for the module type; `name()` returns `\"{module}\"`.
- Declare dependencies by name in `dependencies()`; the registry rejects cycles and missing modules at preflight.
- Keep state private and expose services through module methods or `AppContext` extension state.
- Register the module's routes in `register_routes`, and health checks for external resources it owns.
- Add a deterministic test that boots the module with `rume-testing`.
"
            )
        }
        "new-route" => {
            let module = arg(arguments, "module");
            let path = arg(arguments, "path");
            let method = arguments.get("method").map(String::as_str).unwrap_or("GET");
            let handler = arguments
                .get("handler")
                .map(|handler| format!("- Handler: `{handler}`\n"))
                .unwrap_or_default();
            format!(
                "\
## Task

Add an HTTP route to module `{module}`:
- Method: `{method}`
- Path: `{path}`
{handler}
Requirements:
- Register the route through the owning module's `register_routes`.
- Use typed extractors (`Path`, `Query`, `Json`) and validate inputs.
- Return `Result<_, AppError>` with the right status variant; never hand-build a 500 body.
- Add a `rume-testing` integration test covering success and each error response.
"
            )
        }
        "add-migration" => {
            let migration = arg(arguments, "name");
            let dialect = arguments.get("dialect").map(String::as_str);
            let dialect_line = dialect
                .map(|dialect| format!("\n- Target dialect: `{dialect}`"))
                .unwrap_or_default();
            let placeholders = dialect
                .map(placeholder_hint)
                .unwrap_or("the active dialect's native placeholders");
            format!(
                "\
## Task

Create a reversible migration named `{migration}`.{dialect_line}

Requirements:
- Produce `{migration}.up.sql` and `{migration}.down.sql` (or run `rume make:migration {migration}`).
- Bind every data value with parameters ({placeholders}); never interpolate values into SQL.
- Make the down migration truly reverse the up migration.
- Prefer additive, online-safe DDL; call out table rewrites, backfills, and locking.
- Validate with `rume sql:check --migrations` and `rume sql:check --migrations --production`.
"
            )
        }
        "write-test" => {
            let target = arg(arguments, "target");
            let kind = arguments
                .get("kind")
                .map(String::as_str)
                .unwrap_or("target");
            format!(
                "\
## Task

Write a deterministic test for `{target}` ({kind}).

Requirements:
- Use `rume-testing::TestServer` for integration tests; keep unit tests next to the code.
- No `sleep`, no `#[ignore]`: use `Notify` barriers, poll-until helpers, or paused time.
- Assert the full observable behavior: status, body schema, and side effects (database rows, queued jobs, emitted events).
- Isolate state per test (fresh schema or namespace) so tests can run in parallel.
"
            )
        }
        "debug-500" => {
            let route = arguments
                .get("route")
                .map(|route| format!(" on `{route}`"))
                .unwrap_or_default();
            let error = arguments
                .get("error")
                .map(|error| format!("\n\nReported error:\n```\n{error}\n```"))
                .unwrap_or_default();
            format!(
                "\
## Task

Diagnose a 500 response{route}.{error}

Requirements:
- Find the handler and follow the error to its origin; fix the cause, not the symptom.
- Log the real error with `tracing::error!` (include the request id) and return `AppError::internal` with a static opaque message.
- Never return raw database, broker, or TLS errors, SQL, or secrets to the client; do not bypass `AppError` redaction.
- Add a regression test that reproduces the failure deterministically.
"
            )
        }
        "review-sql" => {
            let path = arg(arguments, "path");
            let dialect = arguments.get("dialect").map(String::as_str);
            let placeholders = dialect
                .map(placeholder_hint)
                .unwrap_or("the active dialect's native placeholders");
            let production = arguments.get("production").map(String::as_str) == Some("true");
            let production_line = if production {
                "- Apply production migration-safety rules (locking DDL, table rewrites, backfills).\n"
            } else {
                ""
            };
            format!(
                "\
## Task

Review `{path}` for correctness, safety, and performance.

Check:
- Every value is bound as a parameter; flag string interpolation or concatenation.
- Placeholders match the dialect ({placeholders}).
- Multi-statement writes use explicit transactions.
- Indexes cover filters and joins; no `SELECT *` in hot paths.
{production_line}- Migrations have a working down path and do not rewrite large tables without a plan.
Return findings grouped by severity with file/line references and concrete fixes.
"
            )
        }
        _ => String::new(),
    }
}

fn placeholder_hint(dialect: &str) -> &'static str {
    match dialect.parse::<SqlDialect>() {
        Ok(SqlDialect::Postgres) => "$1, $2, ...",
        Ok(SqlDialect::Sqlite) => "?1, ?2, ...",
        Ok(SqlDialect::MySql) => "?, ?, ...",
        // Why: MCP clients may send an unrecognized dialect string; that is user
        // input, not a fourth SQL dialect.
        Err(_) => "the dialect's native placeholders",
    }
}

fn manifest_slice(snapshot: &ProjectSnapshot, sections: &[&str]) -> String {
    let manifest = snapshot.manifest();
    let mut slice = Map::new();
    if let Ok(project) = serde_json::to_value(&manifest.project) {
        slice.insert("project".to_string(), project);
    }
    for section in sections {
        let value = match *section {
            "modules" => serde_json::to_value(&manifest.modules),
            "routes" => serde_json::to_value(&manifest.routes),
            "config" => serde_json::to_value(&manifest.config),
            "tasks" => serde_json::to_value(&manifest.tasks),
            "migrations" => serde_json::to_value(&manifest.migrations),
            "capabilities" => serde_json::to_value(&manifest.capabilities),
            _ => continue,
        };
        if let Ok(value) = value {
            slice.insert((*section).to_string(), value);
        }
    }
    serde_json::to_string_pretty(&Value::Object(slice)).unwrap_or_else(|_| "{}".to_string())
}

const CONVENTIONS: &str = "\
## Rume conventions

- Explicit modules: every domain is a `Module`; dependencies are declared by name and validated at preflight (cycles and missing modules fail closed).
- Errors: return `AppError` for client-facing statuses. For 500s, log the real error with `tracing::error!` and return a static opaque message; never leak database, broker, TLS, SQL, or secret values.
- Tests: deterministic with `rume-testing`; no sleeps, no `#[ignore]`, no wall-clock races.
- SQL: always bind parameters; use the active dialect's placeholders; wrap multi-statement writes in explicit transactions and run `rume sql:check`.
- Safety: `#![forbid(unsafe_code)]`; fail closed; never log secrets.
";

#[cfg(test)]
mod tests {
    use rume_manifest::{ConfigEntry, ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry};

    use super::*;

    fn snapshot() -> ProjectSnapshot {
        ProjectSnapshot::new(
            ManifestBuilder::new(ProjectInfo::new("demo"))
                .module(ModuleEntry::new("orders").with_routes(["orders.index"]))
                .route(
                    RouteEntry::new("GET", "/orders")
                        .named("orders.index")
                        .in_module("orders"),
                )
                .config(ConfigEntry::new("database.url").secret())
                .build()
                .expect("valid manifest"),
        )
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    #[test]
    fn catalog_lists_every_prompt_with_typed_arguments() {
        let catalog = catalog();
        assert_eq!(
            catalog
                .iter()
                .map(|prompt| prompt.name.as_str())
                .collect::<Vec<_>>(),
            [
                "new-module",
                "new-route",
                "add-migration",
                "write-test",
                "debug-500",
                "review-sql"
            ]
        );
        for prompt in &catalog {
            assert!(!prompt.description.is_empty());
            assert!(!prompt.arguments.is_empty());
        }
        let new_route = catalog
            .iter()
            .find(|prompt| prompt.name == "new-route")
            .expect("new-route");
        let required: Vec<&str> = new_route
            .arguments
            .iter()
            .filter(|argument| argument.required)
            .map(|argument| argument.name.as_str())
            .collect();
        assert_eq!(required, ["module", "path"]);
    }

    #[test]
    fn get_embeds_manifest_slice_and_conventions() {
        let response = get(
            "new-route",
            &object(json!({
                "module": "orders",
                "path": "/orders/{id}",
                "method": "GET"
            })),
            &snapshot(),
        )
        .expect("prompt");
        assert_eq!(response["messages"][0]["role"], "user");
        assert_eq!(response["messages"][0]["content"]["type"], "text");
        let text = response["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("orders.index"), "manifest route missing");
        assert!(text.contains("## Rume conventions"));
        assert!(text.contains("AppError"));
        assert!(text.contains("parameter"));
    }

    #[test]
    fn get_never_embeds_config_secret_values() {
        let snapshot = ProjectSnapshot::new(
            ManifestBuilder::new(ProjectInfo::new("demo"))
                .config(ConfigEntry::new("database.url").secret())
                .build()
                .expect("manifest"),
        )
        .with_config(json!({ "database": { "url": "postgres://user:hunter2@localhost/db" } }));
        let response = get(
            "review-sql",
            &object(json!({ "path": "migrations/001_init.sql" })),
            &snapshot,
        )
        .expect("prompt");
        let text = response["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(!text.contains("hunter2"));
        assert!(text.contains("database.url"));
    }

    #[test]
    fn missing_unknown_and_invalid_arguments_are_rejected() {
        let snapshot = snapshot();
        for (prompt, arguments) in [
            ("new-module", json!({})),
            ("new-module", json!({ "name": "" })),
            ("new-module", json!({ "name": "billing", "extra": "x" })),
            ("new-module", json!({ "name": 5 })),
            ("new-route", json!({ "module": "orders", "path": "orders" })),
            (
                "new-route",
                json!({ "module": "orders", "path": "/orders", "method": "TRACE" }),
            ),
            ("add-migration", json!({ "name": "x", "dialect": "oracle" })),
            (
                "review-sql",
                json!({ "path": "sql/001.sql", "production": "yes" }),
            ),
        ] {
            let error = get(prompt, &object(arguments), &snapshot)
                .expect_err("must reject invalid arguments");
            assert_eq!(error.code(), -32602, "prompt {prompt}: {error}");
        }
    }

    #[test]
    fn unknown_prompt_is_rejected() {
        let error = get("nope", &Map::new(), &snapshot()).expect_err("unknown prompt");
        assert_eq!(error.code(), -32602);
        assert!(error.to_string().contains("unknown prompt 'nope'"));
    }
}
