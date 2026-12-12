//! Compact project context for agent prompts.
//!
//! The Markdown view is intentionally terse: identity, module DAG, routes,
//! configuration keys, registered tasks/jobs/events, and capabilities. The JSON
//! view is the same manifest slice for tools that prefer structured input.
//! Configuration values are never rendered, only key metadata.

use std::fmt::Write as _;

use rume_manifest::Manifest;
use serde_json::{Map, Value, json};

/// Renders compact Markdown context for the manifest.
pub fn render_context(manifest: &Manifest) -> String {
    let mut out = String::new();
    out.push_str("# Project context\n\n## Identity\n\n");
    let name = &manifest.project.name;
    let rume = &manifest.rume_version;
    let schema = &manifest.schema_version;
    let _ = writeln!(out, "- Project: `{name}`");
    let _ = writeln!(out, "- Rume: `{rume}` (manifest schema `{schema}`)");
    if let Some(dialect) = &manifest.project.dialect {
        let _ = writeln!(out, "- SQL dialect: `{dialect}`");
    }
    out.push('\n');

    out.push_str("## Modules\n\n");
    if manifest.modules.is_empty() {
        out.push_str("_None registered._\n");
    } else {
        for module in &manifest.modules {
            let _ = write!(out, "- `{}`", module.name);
            if !module.dependencies.is_empty() {
                let _ = write!(out, " depends on {}", code_list(&module.dependencies));
            }
            if !module.routes.is_empty() {
                let _ = write!(out, "; routes: {}", code_list(&module.routes));
            }
            out.push('\n');
        }
    }
    out.push('\n');

    out.push_str("## Routes\n\n");
    if manifest.routes.is_empty() {
        out.push_str("_None registered._\n");
    } else {
        out.push_str("| Method | Path | Name | Module |\n| --- | --- | --- | --- |\n");
        for route in &manifest.routes {
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | {} |",
                route.method,
                cell(&route.path),
                code_or_dash(route.name.as_deref()),
                code_or_dash(route.module.as_deref())
            );
        }
    }
    out.push('\n');

    out.push_str("## Configuration keys\n\n");
    if manifest.config.is_empty() {
        out.push_str("_None registered._\n");
    } else {
        out.push_str("| Key | Secret | Required |\n| --- | --- | --- |\n");
        for entry in &manifest.config {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} |",
                cell(&entry.key),
                yes_no(entry.secret),
                yes_no(entry.required)
            );
        }
    }
    out.push('\n');

    if !manifest.tasks.is_empty() {
        out.push_str("## Tasks\n\n");
        for task in &manifest.tasks {
            let _ = writeln!(out, "- `{}` — {}", task.name, task.description);
        }
        out.push('\n');
    }

    if !manifest.jobs.is_empty() {
        out.push_str("## Jobs\n\n");
        for job in &manifest.jobs {
            match &job.queue {
                Some(queue) => {
                    let _ = writeln!(out, "- `{}` (queue `{queue}`)", job.name);
                }
                None => {
                    let _ = writeln!(out, "- `{}`", job.name);
                }
            }
        }
        out.push('\n');
    }

    if !manifest.events.is_empty() {
        out.push_str("## Events\n\n");
        for event in &manifest.events {
            let plural = if event.subscribers == 1 { "" } else { "s" };
            let _ = writeln!(
                out,
                "- `{}` ({} subscriber{plural})",
                event.r#type, event.subscribers
            );
        }
        out.push('\n');
    }

    if !manifest.packages.is_empty() {
        out.push_str("## Packages\n\n");
        for package in &manifest.packages {
            let _ = writeln!(out, "- `{}` {}", package.name, package.version);
        }
        out.push('\n');
    }

    if !manifest.workflows.is_empty() {
        out.push_str("## Workflows\n\n");
        for workflow in &manifest.workflows {
            let _ = write!(out, "- `{}`", workflow.name);
            if !workflow.steps.is_empty() {
                let _ = write!(out, " steps: {}", code_list(&workflow.steps));
            }
            out.push('\n');
        }
        out.push('\n');
    }

    if !manifest.channels.is_empty() {
        out.push_str("## Channels\n\n");
        for channel in &manifest.channels {
            let _ = writeln!(out, "- `{}` ({:?})", channel.name, channel.visibility);
        }
        out.push('\n');
    }

    if let Some(migrations) = &manifest.migrations {
        out.push_str("## Migrations\n\n");
        let embedded = if migrations.embedded {
            "embedded"
        } else {
            "not embedded"
        };
        let _ = writeln!(out, "- {} migration(s), {embedded}", migrations.count);
        out.push('\n');
    }

    out.push_str("## Capabilities\n\n");
    if manifest.capabilities.is_empty() {
        out.push_str("_None compiled._\n");
    } else {
        for capability in &manifest.capabilities {
            let _ = writeln!(out, "- `{capability}`");
        }
    }

    out
}

/// Projects the context as the raw manifest slice.
///
/// Configuration entries are reduced to key metadata so a value (including a
/// badly behaved default) can never leak, and an absolute project root is
/// omitted.
pub fn context_json(manifest: &Manifest) -> Value {
    let mut map = Map::new();
    map.insert("schema_version".to_string(), json!(manifest.schema_version));
    map.insert("rume_version".to_string(), json!(manifest.rume_version));
    map.insert("project".to_string(), project_json(manifest));
    insert_section(&mut map, "modules", &manifest.modules);
    insert_section(&mut map, "routes", &manifest.routes);
    let config = config_json(manifest);
    if !config.is_empty() {
        map.insert("config".to_string(), Value::Array(config));
    }
    insert_section(&mut map, "packages", &manifest.packages);
    insert_section(&mut map, "tasks", &manifest.tasks);
    insert_section(&mut map, "jobs", &manifest.jobs);
    insert_section(&mut map, "events", &manifest.events);
    insert_section(&mut map, "workflows", &manifest.workflows);
    insert_section(&mut map, "channels", &manifest.channels);
    if let Some(migrations) = &manifest.migrations {
        map.insert("migrations".to_string(), json!(migrations));
    }
    insert_section(&mut map, "capabilities", &manifest.capabilities);
    Value::Object(map)
}

fn project_json(manifest: &Manifest) -> Value {
    let mut map = Map::new();
    map.insert("name".to_string(), json!(manifest.project.name));
    if let Some(dialect) = &manifest.project.dialect {
        map.insert("dialect".to_string(), json!(dialect));
    }
    let root = &manifest.project.root;
    if !root.is_empty() && !is_absolute_root(root) {
        map.insert("root".to_string(), json!(root));
    }
    Value::Object(map)
}

/// Whether `root` names an absolute location on any supported platform.
///
/// Manifests are generated on one OS and read on another, so a POSIX root must
/// count as absolute on Windows, and a Windows drive root on Unix.
fn is_absolute_root(root: &str) -> bool {
    std::path::Path::new(root).is_absolute()
        || root.starts_with('/')
        || root.starts_with('\\')
        || matches!(root.as_bytes(), [_, b':', b'/' | b'\\', ..])
}

fn config_json(manifest: &Manifest) -> Vec<Value> {
    manifest
        .config
        .iter()
        .map(|entry| {
            json!({
                "key": entry.key,
                "secret": entry.secret,
                "required": entry.required,
            })
        })
        .collect()
}

fn insert_section<T: serde::Serialize>(map: &mut Map<String, Value>, key: &str, value: &T) {
    let Ok(value) = serde_json::to_value(value) else {
        return;
    };
    let empty = matches!(&value, Value::Array(items) if items.is_empty());
    if !empty {
        map.insert(key.to_string(), value);
    }
}

fn code_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("`{value}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn code_or_dash(value: Option<&str>) -> String {
    value
        .map(|value| format!("`{value}`"))
        .unwrap_or_else(|| "-".to_string())
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use rume_manifest::{
        ConfigEntry, EventEntry, JobEntry, ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry,
        TaskEntry,
    };

    use super::*;

    fn manifest() -> Manifest {
        ManifestBuilder::new(ProjectInfo::new("demo").with_dialect("postgres"))
            .module(
                ModuleEntry::new("orders")
                    .depends_on("users")
                    .with_routes(["orders.index"]),
            )
            .module(ModuleEntry::new("users"))
            .route(
                RouteEntry::new("GET", "/orders")
                    .named("orders.index")
                    .in_module("orders"),
            )
            .config(ConfigEntry::new("app.name"))
            .config(ConfigEntry::new("database.url").secret().required())
            .task(TaskEntry::new("cleanup", "Remove expired sessions"))
            .job(JobEntry::new("send-email").on_queue("email"))
            .event(EventEntry::new("order.created", 2))
            .capability("graphql")
            .build()
            .expect("valid manifest")
    }

    #[test]
    fn context_lists_modules_routes_and_config_keys() {
        let text = render_context(&manifest());
        assert!(text.contains("`orders`"));
        assert!(text.contains("depends on `users`"));
        assert!(text.contains("| `GET` | `/orders` | `orders.index` | `orders` |"));
        assert!(text.contains("| `database.url` | yes | yes |"));
        assert!(text.contains("| `app.name` | no | no |"));
        assert!(text.contains("`cleanup`"));
        assert!(text.contains("queue `email`"));
        assert!(text.contains("`order.created` (2 subscribers)"));
        assert!(text.contains("`graphql`"));
    }

    #[test]
    fn context_never_renders_config_values() {
        let manifest = ManifestBuilder::new(ProjectInfo::new("demo"))
            // Why: a secret entry may not carry a default (manifest validation),
            // and context rendering must never print config values anyway.
            .config(
                ConfigEntry::new("database.url")
                    .with_default("postgres://user:hunter2@localhost/db"),
            )
            .config(ConfigEntry::new("app.name").with_default("demo"))
            .build()
            .expect("valid manifest");

        let text = render_context(&manifest);
        assert!(text.contains("database.url"));
        assert!(!text.contains("hunter2"), "secret default leaked: {text}");
        assert!(!text.contains("postgres://"));

        let json = context_json(&manifest).to_string();
        assert!(json.contains("database.url"));
        assert!(!json.contains("hunter2"), "secret default leaked: {json}");
        assert!(!json.contains("postgres://"));
    }

    #[test]
    fn context_json_mirrors_the_manifest_slice() {
        let manifest = manifest();
        let json = context_json(&manifest);
        assert_eq!(json["project"]["name"], "demo");
        assert_eq!(json["project"]["dialect"], "postgres");
        assert_eq!(json["modules"][0]["name"], "orders");
        assert_eq!(json["routes"][0]["path"], "/orders");
        assert_eq!(json["config"][0]["key"], "app.name");
        assert_eq!(json["config"][1]["secret"], true);
        assert_eq!(json["tasks"][0]["name"], "cleanup");
        assert_eq!(json["jobs"][0]["queue"], "email");
        assert_eq!(json["events"][0]["type"], "order.created");
        assert_eq!(json["capabilities"][0], "graphql");
    }

    #[test]
    fn context_omits_absolute_project_roots() {
        let manifest = ManifestBuilder::new(
            ProjectInfo::new("demo").with_root("/home/someone/private/project"),
        )
        .build()
        .expect("valid manifest");

        let text = render_context(&manifest);
        assert!(!text.contains("/home/someone"));
        let json = context_json(&manifest).to_string();
        assert!(!json.contains("/home/someone"));
    }

    #[test]
    fn empty_manifest_context_is_still_valid() {
        let manifest = ManifestBuilder::new(ProjectInfo::new("demo"))
            .build()
            .expect("valid manifest");
        let text = render_context(&manifest);
        assert!(text.contains("_None registered._"));
        assert!(text.contains("_None compiled._"));
        let json = context_json(&manifest);
        assert!(json.get("routes").is_none());
        assert_eq!(json["project"]["name"], "demo");
    }
}
