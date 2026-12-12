//! Manifest assembly for [`ApplicationMode::Inspect`](crate::app::ApplicationMode).
//!
//! The manifest is the machine-readable description consumed by the dev
//! dashboard, MCP servers, code generators, and `rume doctor`. This module
//! converts runtime registries into manifest entries without booting the
//! server, running module hooks, or connecting to a database.

use std::path::Path;
use std::sync::Arc;

use rume_http::routing::{Matcher, RouteInfo};
use rume_manifest::{
    ChannelEntry, ConfigEntry, EventEntry, JobEntry, Manifest, ManifestBuilder, ManifestError,
    MigrationsInfo, ModuleEntry, PackageEntry, ProjectInfo, RouteEntry, RouteParam, TaskEntry,
    WorkflowEntry,
};

use crate::app::ProjectPaths;
use crate::app::builder::router::ModuleRouteOwners;
use crate::app::task::TaskInfo;
use crate::module::Module;

/// Tag wrapping the manifest JSON on stdout.
pub(crate) const MANIFEST_START_TAG: &str = "__RUME_MANIFEST_JSON_START__";
/// Closing tag for the manifest JSON.
pub(crate) const MANIFEST_END_TAG: &str = "__RUME_MANIFEST_JSON_END__";

/// What an inspect invocation asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InspectTarget {
    /// The route registry only (legacy `rume list:routes` path).
    Routes,
    /// The full application manifest.
    Manifest,
    /// The manifest and the OpenAPI spec from a single application boot.
    Bundle,
}

/// Resolves the requested inspect target from supplied env/argv.
///
/// Precedence matches the environment: `RUME_INSPECT` wins, then explicit
/// flags. A bare `--inspect` means the manifest, since it is the superset.
/// This function reads no process state; `ProcessOverrides` supplies the values.
pub(crate) fn parse_target(
    env: impl Fn(&str) -> Option<String>,
    args: &[String],
) -> Option<InspectTarget> {
    if let Some(value) = env("RUME_INSPECT").filter(|value| !value.is_empty()) {
        return Some(match value.as_str() {
            "routes" => InspectTarget::Routes,
            "bundle" => InspectTarget::Bundle,
            _ => InspectTarget::Manifest,
        });
    }

    for arg in args {
        if arg == "--rume-inspect-routes" {
            return Some(InspectTarget::Routes);
        }
        if arg == "--rume-inspect-manifest" || arg == "--inspect" {
            return Some(InspectTarget::Manifest);
        }
        if arg == "--rume-inspect-bundle" {
            return Some(InspectTarget::Bundle);
        }
        if let Some(value) = arg.strip_prefix("--rume-inspect=") {
            return Some(match value {
                "routes" => InspectTarget::Routes,
                "bundle" => InspectTarget::Bundle,
                _ => InspectTarget::Manifest,
            });
        }
    }

    None
}

/// Builds module entries from the registered module list, attaching the
/// routes each module registered.
pub(crate) fn module_entries(
    modules: &[Arc<dyn Module>],
    owners: &ModuleRouteOwners,
) -> Vec<ModuleEntry> {
    modules
        .iter()
        .map(|module| {
            let mut entry =
                ModuleEntry::new(module.name()).with_dependencies(module.dependencies());
            if let Some(routes) = owners.get(module.name()) {
                entry.routes = routes.iter().map(|(_, path)| path.clone()).collect();
            }
            entry
        })
        .collect()
}

/// Builds route entries from the canonical route registry, attributing each
/// route to the module that registered it.
pub(crate) fn route_entries(routes: &[RouteInfo], owners: &ModuleRouteOwners) -> Vec<RouteEntry> {
    routes
        .iter()
        .map(|route| {
            let mut entry = RouteEntry::new(route.method.as_str(), &route.path);
            let method = route.method.as_str();
            if let Some((module, _)) = owners.iter().find(|(_, owned)| {
                owned
                    .iter()
                    .any(|(owned_method, path)| owned_method == method && path == &route.path)
            }) {
                entry = entry.in_module(module.clone());
            }

            if let Some(name) = &route.name {
                entry = entry.named(name);
            }

            for param in &route.params {
                let mut manifest_param = RouteParam::new(param);
                if let Some((_, matcher)) = route.matchers.iter().find(|(name, _)| name == param) {
                    manifest_param = manifest_param.with_matcher(matcher_name(matcher));
                }
                entry = entry.param(manifest_param);
            }

            if let Some(schema) = &route.request_schema
                && let Ok(value) = serde_json::to_value(schema)
            {
                entry = entry.with_request_schema(value);
            }

            entry
        })
        .collect()
}

fn matcher_name(matcher: &Matcher) -> &'static str {
    match matcher {
        Matcher::Number => "number",
        Matcher::Uuid => "uuid",
        Matcher::Slug => "slug",
    }
}

/// Builds task entries from the task registry snapshot.
pub(crate) fn task_entries(tasks: &[TaskInfo]) -> Vec<TaskEntry> {
    tasks
        .iter()
        .map(|task| TaskEntry::new(&task.name, &task.description))
        .collect()
}

/// Manifest entries contributed by modules or application code.
///
/// Jobs, events, workflows, and realtime channels are registered inside the
/// application's own runtime objects instead of the builder, so they reach the
/// manifest through explicit contributions (`RumeBuilder::manifest_job`, ...).
#[derive(Debug, Clone, Default)]
pub struct ManifestExtras {
    /// Registered background jobs.
    pub jobs: Vec<JobEntry>,
    /// Domain event types and subscriber counts.
    pub events: Vec<EventEntry>,
    /// Durable workflows.
    pub workflows: Vec<WorkflowEntry>,
    /// Realtime channel patterns.
    pub channels: Vec<ChannelEntry>,
}

/// Environment lookup supplied by the caller.
///
/// Manifest assembly never reads the process environment itself: the run
/// boundary (or a test) decides which values the manifest should see.
pub(crate) type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Assembles a validated manifest from already-collected parts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble(
    paths: &ProjectPaths,
    modules: &[ModuleEntry],
    packages: &[PackageEntry],
    tasks: &[TaskEntry],
    routes: &[RouteInfo],
    owners: &ModuleRouteOwners,
    extras: &ManifestExtras,
    env: EnvLookup<'_>,
) -> Result<Manifest, ManifestError> {
    let mut builder = ManifestBuilder::new(project_info(paths, env));

    for module in modules {
        builder = builder.module(module.clone());
    }
    for package in packages {
        builder = builder.package(package.clone());
    }
    for route in route_entries(routes, owners) {
        builder = builder.route(route);
    }
    for entry in config_entries(paths, env) {
        builder = builder.config(entry);
    }
    for task in tasks {
        builder = builder.task(task.clone());
    }
    for job in &extras.jobs {
        builder = builder.job(job.clone());
    }
    for event in &extras.events {
        builder = builder.event(event.clone());
    }
    for workflow in &extras.workflows {
        builder = builder.workflow(workflow.clone());
    }
    for channel in &extras.channels {
        builder = builder.channel(channel.clone());
    }
    if let Some(migrations) = migrations_info(paths) {
        builder = builder.migrations(migrations.embedded, migrations.count);
    }
    for capability in capabilities(env) {
        builder = builder.capability(capability);
    }

    builder.build()
}

fn project_info(paths: &ProjectPaths, env: EnvLookup<'_>) -> ProjectInfo {
    let name = paths
        .root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("rume-app")
        .to_string();

    let mut project = ProjectInfo::new(name).with_root(display_relative(&paths.root, &cwd()));
    if let Some(dialect) = detect_dialect(env) {
        project = project.with_dialect(dialect.as_str());
    }
    project
}

fn cwd() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

fn display_relative(path: &Path, base: &Path) -> String {
    match path.strip_prefix(base) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_string(),
        Ok(relative) => relative.display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

fn detect_dialect(env: EnvLookup<'_>) -> Option<rume_foundation::SqlDialect> {
    let url = env("DATABASE_URL")?;
    rume_foundation::SqlDialect::from_database_url(&url).ok()
}

fn config_entries(paths: &ProjectPaths, env: EnvLookup<'_>) -> Vec<ConfigEntry> {
    let mut entries = Vec::new();

    // Why: `source_map` expects the project root and appends `config/` itself;
    // passing the config directory produced a doubled `config/config/` path.
    if paths.config.is_dir()
        && let Ok(map) = rume_foundation::config::source_map(&paths.root)
    {
        for (key, file) in map.sources {
            entries.push(
                ConfigEntry::new(key)
                    .with_source(format!("file:{}", display_relative(&file, &paths.root)))
                    .detect_secret(),
            );
        }
    }

    for key in [
        "DATABASE_URL",
        "MYSQL_URL",
        "REDIS_URL",
        "NATS_URL",
        "RABBITMQ_URL",
        "S3_ENDPOINT",
    ] {
        if env(key).is_some() {
            entries.push(ConfigEntry::new(key).with_source("env").detect_secret());
        }
    }

    entries
}

fn migrations_info(paths: &ProjectPaths) -> Option<MigrationsInfo> {
    let dir = paths.root.join("migrations");
    if !dir.is_dir() {
        return None;
    }

    let count = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".up.sql"))
        .count();

    Some(MigrationsInfo {
        // Why: embedding happens at compile time in the application crate; a
        // runtime manifest cannot observe it, so report what it can verify.
        embedded: false,
        count,
    })
}

fn capabilities(env: EnvLookup<'_>) -> Vec<String> {
    let mut caps = vec![
        "http".to_string(),
        "manifest".to_string(),
        "modules".to_string(),
        "openapi".to_string(),
    ];
    // Why: only claim capabilities this build actually compiled in; the
    // realtime surface is behind a feature (`S-MANIFEST-CAPS`).
    if cfg!(feature = "realtime") {
        caps.push("realtime".to_string());
    }
    for (enabled, name) in [
        (cfg!(feature = "tls"), "tls"),
        (cfg!(feature = "acme"), "acme"),
        (cfg!(feature = "static-embed"), "static-embed"),
    ] {
        if enabled {
            caps.push(name.to_string());
        }
    }

    // Why: the backend/broker/mailer crates are linked by the `rume` facade,
    // whose features this crate cannot observe. What the running application
    // actually configured is visible in the environment, so report that.
    if let Some(dialect) = detect_dialect(env) {
        caps.push(dialect.as_str().to_string());
    }
    for (key, name) in [
        ("REDIS_URL", "redis"),
        ("NATS_URL", "nats"),
        ("RABBITMQ_URL", "rabbitmq"),
        ("S3_ENDPOINT", "s3"),
        ("SMTP_ADDR", "mailer"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "otel"),
    ] {
        if env(key).is_some() {
            caps.push(name.to_string());
        }
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_only_claim_compiled_features() {
        let caps = capabilities(&|_| None);
        assert_eq!(
            caps.contains(&"realtime".to_string()),
            cfg!(feature = "realtime"),
            "the manifest must not claim the realtime surface when it is not compiled in: {caps:?}"
        );
        // Structural surfaces are always present.
        for always in ["http", "manifest", "modules", "openapi"] {
            assert!(
                caps.contains(&always.to_string()),
                "missing {always}: {caps:?}"
            );
        }
        // Environment-configured adapters are reported from the environment.
        let with_redis = capabilities(&|key| (key == "REDIS_URL").then(|| "redis://x".to_string()));
        assert!(with_redis.contains(&"redis".to_string()));
    }

    #[test]
    fn display_relative_uses_dot_for_the_base_itself() {
        let base = Path::new("/tmp/project");
        assert_eq!(display_relative(base, base), ".");
        assert_eq!(
            display_relative(Path::new("/tmp/project/config/app.toml"), base),
            "config/app.toml"
        );
    }

    #[test]
    fn inspect_config_entries_reads_root_config_app_toml() {
        struct TempProject(std::path::PathBuf);
        impl Drop for TempProject {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!(
            "rume-inspect-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        let project = TempProject(root.clone());
        std::fs::create_dir_all(root.join("config")).expect("config dir");
        std::fs::write(
            root.join("config").join("app.toml"),
            "[app]\nname = \"inspect-root\"\n",
        )
        .expect("app.toml");

        let paths = ProjectPaths::from_root(&project.0);
        let env = |_: &str| None;
        let entries = config_entries(&paths, &env);
        assert!(
            entries
                .iter()
                .any(|entry| entry.key.starts_with("app") && entry.source.starts_with("file:")),
            "root config/app.toml must be discovered: {entries:?}"
        );
    }

    #[test]
    fn matcher_names_are_stable() {
        assert_eq!(matcher_name(&Matcher::Number), "number");
        assert_eq!(matcher_name(&Matcher::Uuid), "uuid");
        assert_eq!(matcher_name(&Matcher::Slug), "slug");
    }

    #[test]
    fn assemble_collects_modules_tasks_and_routes() {
        let paths =
            ProjectPaths::from_root(std::env::temp_dir().join("rume-manifest-assemble-test"));
        let modules = vec![
            ModuleEntry::new("users"),
            ModuleEntry::new("orders").depends_on("users"),
        ];
        let tasks = vec![TaskEntry::new("cleanup", "Remove expired sessions")];
        let routes = vec![
            RouteInfo::new(
                axum::http::Method::GET,
                "/orders/{id}",
                Some("orders.show".to_string()),
                vec!["id".to_string()],
            )
            .with_matchers(vec![("id".to_string(), Matcher::Number)]),
        ];

        let packages = vec![PackageEntry::new("billing", "1.2.3").with_rume_version_req("^0.1.0")];
        let mut owners = ModuleRouteOwners::new();
        owners.insert(
            "orders".to_string(),
            vec![("GET".to_string(), "/orders/{id}".to_string())],
        );
        let manifest = assemble(
            &paths,
            &modules,
            &packages,
            &tasks,
            &routes,
            &owners,
            &ManifestExtras::default(),
            &|_| None,
        )
        .expect("valid manifest");

        assert_eq!(manifest.project.name, "rume-manifest-assemble-test");
        assert_eq!(
            manifest
                .modules
                .iter()
                .map(|module| module.name.as_str())
                .collect::<Vec<_>>(),
            ["orders", "users"]
        );
        assert_eq!(manifest.modules[0].dependencies, ["users"]);
        assert_eq!(manifest.packages, packages);
        assert_eq!(manifest.tasks, tasks);
        assert_eq!(manifest.routes.len(), 1);
        assert_eq!(manifest.routes[0].name.as_deref(), Some("orders.show"));
        assert_eq!(manifest.routes[0].module.as_deref(), Some("orders"));
        assert_eq!(manifest.routes[0].params[0].name, "id");
        assert_eq!(
            manifest.routes[0].params[0].matcher.as_deref(),
            Some("number")
        );
    }
}
