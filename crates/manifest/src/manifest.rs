//! The manifest envelope, builder, validation, and section projection.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::config::ConfigEntry;
use crate::error::ManifestError;
use crate::messaging::{ChannelEntry, EventEntry, JobEntry, WorkflowEntry};
use crate::module::ModuleEntry;
use crate::package::PackageEntry;
use crate::project::ProjectInfo;
use crate::route::RouteEntry;
use crate::task::TaskEntry;

/// Current manifest schema version.
pub const SCHEMA_VERSION: &str = "1.0.0";

/// Schema major version this build understands.
pub const SCHEMA_MAJOR: u64 = 1;

/// Default maximum serialized manifest size (8 MiB).
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Embedded migration metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationsInfo {
    /// Whether migrations are embedded at compile time.
    pub embedded: bool,
    /// Number of discovered migrations.
    pub count: usize,
}

/// The versioned, redacted description of a Rume application.
///
/// ```
/// use rume_manifest::{Manifest, ProjectInfo};
///
/// let mut manifest = Manifest::new(ProjectInfo::new("my-app"));
/// manifest.normalize();
/// assert_eq!(manifest.project.name, "my-app");
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Schema version (`major.minor.patch`).
    pub schema_version: String,
    /// Rume version that produced the manifest.
    pub rume_version: String,
    /// Project identity.
    pub project: ProjectInfo,
    /// Registered modules and dependency edges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules: Vec<ModuleEntry>,
    /// Installed packages, sorted by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<PackageEntry>,
    /// Registered HTTP routes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteEntry>,
    /// Configuration keys (never values).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config: Vec<ConfigEntry>,
    /// Registered one-off tasks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<TaskEntry>,
    /// Registered background jobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<JobEntry>,
    /// Domain event types.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<EventEntry>,
    /// Durable workflows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflows: Vec<WorkflowEntry>,
    /// Realtime channels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<ChannelEntry>,
    /// Embedded migration metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrations: Option<MigrationsInfo>,
    /// Compiled capabilities (`grpc`, `graphql`, `saml`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
}

impl Manifest {
    /// Creates an empty manifest for `project` with the current schema and
    /// Rume versions.
    pub fn new(project: ProjectInfo) -> Self {
        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            rume_version: env!("CARGO_PKG_VERSION").to_string(),
            project,
            modules: Vec::new(),
            packages: Vec::new(),
            routes: Vec::new(),
            config: Vec::new(),
            tasks: Vec::new(),
            jobs: Vec::new(),
            events: Vec::new(),
            workflows: Vec::new(),
            channels: Vec::new(),
            migrations: None,
            capabilities: Vec::new(),
        }
    }

    /// Sorts and deduplicates every collection for deterministic output.
    pub fn normalize(&mut self) {
        self.modules.sort_by(|a, b| a.name.cmp(&b.name));
        for module in &mut self.modules {
            module.dependencies.sort();
            module.dependencies.dedup();
            module.routes.sort();
            module.routes.dedup();
        }

        self.packages.sort_by(|a, b| a.name.cmp(&b.name));
        self.routes
            .sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.method.cmp(&b.method)));
        self.config.sort_by(|a, b| a.key.cmp(&b.key));
        self.tasks.sort_by(|a, b| a.name.cmp(&b.name));
        self.jobs.sort_by(|a, b| a.name.cmp(&b.name));
        self.events.sort_by(|a, b| a.r#type.cmp(&b.r#type));
        self.workflows.sort_by(|a, b| a.name.cmp(&b.name));
        self.channels.sort_by(|a, b| a.name.cmp(&b.name));
        self.capabilities.sort();
        self.capabilities.dedup();
    }

    /// Validates schema version, identities, uniqueness, and dependency edges.
    pub fn validate(&self) -> Result<(), ManifestError> {
        let major = self
            .schema_version
            .split('.')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| ManifestError::Invalid {
                field: "schema_version",
                reason: format!("'{}' is not a semver string", self.schema_version),
            })?;
        if major != SCHEMA_MAJOR {
            return Err(ManifestError::UnsupportedSchemaVersion {
                found: major,
                expected: SCHEMA_MAJOR,
            });
        }

        if self.project.name.trim().is_empty() {
            return Err(ManifestError::Invalid {
                field: "project.name",
                reason: "must not be empty".to_string(),
            });
        }

        let mut module_names = BTreeSet::new();
        for module in &self.modules {
            if module.name.trim().is_empty() {
                return Err(ManifestError::Invalid {
                    field: "modules[].name",
                    reason: "must not be empty".to_string(),
                });
            }
            if !module_names.insert(module.name.clone()) {
                return Err(ManifestError::Duplicate {
                    kind: "module",
                    name: module.name.clone(),
                });
            }
        }
        for module in &self.modules {
            for dependency in &module.dependencies {
                if dependency == &module.name {
                    return Err(ManifestError::Invalid {
                        field: "modules[].dependencies",
                        reason: format!("module '{}' depends on itself", module.name),
                    });
                }
                if !module_names.contains(dependency) {
                    return Err(ManifestError::MissingDependency {
                        module: module.name.clone(),
                        dependency: dependency.clone(),
                    });
                }
            }
        }

        // Why: a self-edge check misses longer cycles (`a -> b -> a`). Kahn's
        // algorithm leaves exactly the cyclic nodes unresolved.
        let mut unresolved: BTreeMap<&str, usize> = self
            .modules
            .iter()
            .map(|module| (module.name.as_str(), module.dependencies.len()))
            .collect();
        let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for module in &self.modules {
            for dependency in &module.dependencies {
                dependents
                    .entry(dependency.as_str())
                    .or_default()
                    .push(module.name.as_str());
            }
        }
        let mut ready: Vec<&str> = unresolved
            .iter()
            .filter(|(_, pending)| **pending == 0)
            .map(|(name, _)| *name)
            .collect();
        while let Some(name) = ready.pop() {
            unresolved.remove(name);
            if let Some(children) = dependents.get(name) {
                for child in children {
                    if let Some(pending) = unresolved.get_mut(child) {
                        *pending -= 1;
                        if *pending == 0 {
                            ready.push(child);
                        }
                    }
                }
            }
        }
        if !unresolved.is_empty() {
            let mut names: Vec<&str> = unresolved.keys().copied().collect();
            names.sort_unstable();
            return Err(ManifestError::Invalid {
                field: "modules[].dependencies",
                reason: format!("dependency cycle among modules: {}", names.join(", ")),
            });
        }

        let mut route_keys = BTreeSet::new();
        let mut route_names = BTreeSet::new();
        for route in &self.routes {
            if route.method.trim().is_empty() || route.path.trim().is_empty() {
                return Err(ManifestError::Invalid {
                    field: "routes[]",
                    reason: "method and path must not be empty".to_string(),
                });
            }
            if !route_keys.insert(format!("{} {}", route.method, route.path)) {
                return Err(ManifestError::Duplicate {
                    kind: "route",
                    name: format!("{} {}", route.method, route.path),
                });
            }
            if let Some(name) = &route.name
                && !route_names.insert(name.clone())
            {
                return Err(ManifestError::Duplicate {
                    kind: "route name",
                    name: name.clone(),
                });
            }
        }

        ensure_unique(self.packages.iter().map(|e| e.name.as_str()), "package")?;
        for package in &self.packages {
            if package.version.trim().is_empty() {
                return Err(ManifestError::Invalid {
                    field: "packages[].version",
                    reason: format!("package '{}' must declare a version", package.name),
                });
            }
        }

        ensure_unique(self.config.iter().map(|e| e.key.as_str()), "config key")?;
        for entry in &self.config {
            if entry.secret && entry.default.is_some() {
                return Err(ManifestError::Invalid {
                    field: "config[].default",
                    reason: format!(
                        "secret config entry '{}' must not carry a default value",
                        entry.key
                    ),
                });
            }
        }
        ensure_unique(self.tasks.iter().map(|e| e.name.as_str()), "task")?;
        ensure_unique(self.jobs.iter().map(|e| e.name.as_str()), "job")?;
        ensure_unique(self.events.iter().map(|e| e.r#type.as_str()), "event")?;
        ensure_unique(self.workflows.iter().map(|e| e.name.as_str()), "workflow")?;
        ensure_unique(self.channels.iter().map(|e| e.name.as_str()), "channel")?;

        if self.capabilities.iter().any(|c| c.trim().is_empty()) {
            return Err(ManifestError::Invalid {
                field: "capabilities[]",
                reason: "capability names must not be empty".to_string(),
            });
        }

        Ok(())
    }

    /// Serializes the manifest as compact JSON, enforcing the default cap.
    pub fn to_json(&self) -> Result<String, ManifestError> {
        self.to_json_with_limit(DEFAULT_MAX_BYTES)
    }

    /// Serializes the manifest as compact JSON, enforcing `limit` bytes.
    pub fn to_json_with_limit(&self, limit: usize) -> Result<String, ManifestError> {
        let json = serde_json::to_string(self)?;
        if json.len() > limit {
            return Err(ManifestError::TooLarge { limit });
        }
        Ok(json)
    }

    /// Serializes the manifest as pretty JSON, enforcing the default cap.
    pub fn to_json_pretty(&self) -> Result<String, ManifestError> {
        let json = serde_json::to_string_pretty(self)?;
        if json.len() > DEFAULT_MAX_BYTES {
            return Err(ManifestError::TooLarge {
                limit: DEFAULT_MAX_BYTES,
            });
        }
        Ok(json)
    }

    /// Parses and validates a manifest from JSON.
    pub fn from_json(json: &str) -> Result<Self, ManifestError> {
        if json.len() > DEFAULT_MAX_BYTES {
            return Err(ManifestError::TooLarge {
                limit: DEFAULT_MAX_BYTES,
            });
        }
        let manifest: Self = serde_json::from_str(json)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Projects one section as JSON.
    pub fn section_json(
        &self,
        section: ManifestSection,
    ) -> Result<serde_json::Value, ManifestError> {
        let value = match section {
            ManifestSection::Project => serde_json::to_value(&self.project)?,
            ManifestSection::Modules => serde_json::to_value(&self.modules)?,
            ManifestSection::Packages => serde_json::to_value(&self.packages)?,
            ManifestSection::Routes => serde_json::to_value(&self.routes)?,
            ManifestSection::Config => serde_json::to_value(&self.config)?,
            ManifestSection::Tasks => serde_json::to_value(&self.tasks)?,
            ManifestSection::Jobs => serde_json::to_value(&self.jobs)?,
            ManifestSection::Events => serde_json::to_value(&self.events)?,
            ManifestSection::Workflows => serde_json::to_value(&self.workflows)?,
            ManifestSection::Channels => serde_json::to_value(&self.channels)?,
            ManifestSection::Migrations => serde_json::to_value(&self.migrations)?,
            ManifestSection::Capabilities => serde_json::to_value(&self.capabilities)?,
        };
        Ok(value)
    }
}

fn ensure_unique<'a, I>(items: I, kind: &'static str) -> Result<(), ManifestError>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen = BTreeSet::new();
    for item in items {
        if item.trim().is_empty() {
            return Err(ManifestError::Invalid {
                field: kind,
                reason: "must not be empty".to_string(),
            });
        }
        if !seen.insert(item) {
            return Err(ManifestError::Duplicate {
                kind,
                name: item.to_string(),
            });
        }
    }
    Ok(())
}

/// A named section of the manifest, used by `rume inspect --section`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManifestSection {
    /// Project identity.
    Project,
    /// Module graph.
    Modules,
    /// Installed packages.
    Packages,
    /// Route registry.
    Routes,
    /// Configuration keys.
    Config,
    /// Registered tasks.
    Tasks,
    /// Background jobs.
    Jobs,
    /// Domain events.
    Events,
    /// Workflows.
    Workflows,
    /// Realtime channels.
    Channels,
    /// Migration metadata.
    Migrations,
    /// Compiled capabilities.
    Capabilities,
}

impl ManifestSection {
    /// Every section, in manifest order.
    pub const ALL: &'static [Self] = &[
        Self::Project,
        Self::Modules,
        Self::Packages,
        Self::Routes,
        Self::Config,
        Self::Tasks,
        Self::Jobs,
        Self::Events,
        Self::Workflows,
        Self::Channels,
        Self::Migrations,
        Self::Capabilities,
    ];

    /// Stable lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Modules => "modules",
            Self::Packages => "packages",
            Self::Routes => "routes",
            Self::Config => "config",
            Self::Tasks => "tasks",
            Self::Jobs => "jobs",
            Self::Events => "events",
            Self::Workflows => "workflows",
            Self::Channels => "channels",
            Self::Migrations => "migrations",
            Self::Capabilities => "capabilities",
        }
    }
}

impl FromStr for ManifestSection {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "project" => Ok(Self::Project),
            "modules" => Ok(Self::Modules),
            "packages" => Ok(Self::Packages),
            "routes" => Ok(Self::Routes),
            "config" => Ok(Self::Config),
            "tasks" => Ok(Self::Tasks),
            "jobs" => Ok(Self::Jobs),
            "events" => Ok(Self::Events),
            "workflows" => Ok(Self::Workflows),
            "channels" => Ok(Self::Channels),
            "migrations" => Ok(Self::Migrations),
            "capabilities" => Ok(Self::Capabilities),
            other => Err(format!(
                "unknown manifest section '{other}' (expected one of: {})",
                Self::ALL
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

/// Incremental builder that normalizes and validates on [`Self::build`].
#[derive(Debug, Clone)]
pub struct ManifestBuilder {
    manifest: Manifest,
}

impl ManifestBuilder {
    /// Starts a manifest for `project`.
    pub fn new(project: ProjectInfo) -> Self {
        Self {
            manifest: Manifest::new(project),
        }
    }

    /// Adds a module.
    pub fn module(mut self, module: ModuleEntry) -> Self {
        self.manifest.modules.push(module);
        self
    }

    /// Adds an installed package.
    pub fn package(mut self, package: PackageEntry) -> Self {
        self.manifest.packages.push(package);
        self
    }

    /// Adds a route.
    pub fn route(mut self, route: RouteEntry) -> Self {
        self.manifest.routes.push(route);
        self
    }

    /// Adds a configuration entry.
    pub fn config(mut self, entry: ConfigEntry) -> Self {
        self.manifest.config.push(entry);
        self
    }

    /// Adds a task.
    pub fn task(mut self, task: TaskEntry) -> Self {
        self.manifest.tasks.push(task);
        self
    }

    /// Adds a job.
    pub fn job(mut self, job: JobEntry) -> Self {
        self.manifest.jobs.push(job);
        self
    }

    /// Adds an event.
    pub fn event(mut self, event: EventEntry) -> Self {
        self.manifest.events.push(event);
        self
    }

    /// Adds a workflow.
    pub fn workflow(mut self, workflow: WorkflowEntry) -> Self {
        self.manifest.workflows.push(workflow);
        self
    }

    /// Adds a channel.
    pub fn channel(mut self, channel: ChannelEntry) -> Self {
        self.manifest.channels.push(channel);
        self
    }

    /// Sets migration metadata.
    pub fn migrations(mut self, embedded: bool, count: usize) -> Self {
        self.manifest.migrations = Some(MigrationsInfo { embedded, count });
        self
    }

    /// Adds a compiled capability.
    pub fn capability(mut self, capability: impl Into<String>) -> Self {
        self.manifest.capabilities.push(capability.into());
        self
    }

    /// Normalizes, validates, and returns the manifest.
    pub fn build(mut self) -> Result<Manifest, ManifestError> {
        self.manifest.normalize();
        self.manifest.validate()?;
        Ok(self.manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigEntry;
    use crate::package::PackageEntry;
    use crate::route::RouteEntry;

    fn sample() -> Manifest {
        ManifestBuilder::new(ProjectInfo::new("test-app"))
            .module(ModuleEntry::new("b"))
            .module(ModuleEntry::new("a").depends_on("b"))
            .package(PackageEntry::new("zeta", "1.0.0"))
            .package(PackageEntry::new("alpha", "2.0.0").with_rume_version_req("^0.1.0"))
            .route(RouteEntry::new("GET", "/z"))
            .route(RouteEntry::new("POST", "/a"))
            .route(RouteEntry::new("GET", "/a"))
            .config(ConfigEntry::new("z.key"))
            .config(ConfigEntry::new("a.key"))
            .task(TaskEntry::new("z", "z"))
            .task(TaskEntry::new("a", "a"))
            .capability("graphql")
            .capability("grpc")
            .capability("graphql")
            .build()
            .expect("valid")
    }

    #[test]
    fn manifest_validate_rejects_secret_entry_with_default_value() {
        let result = ManifestBuilder::new(ProjectInfo::new("test-app"))
            .config(
                ConfigEntry::new("database.password")
                    .secret()
                    .with_default("hunter2"),
            )
            .build();
        assert!(matches!(
            result,
            Err(ManifestError::Invalid {
                field: "config[].default",
                ..
            })
        ));
    }

    #[test]
    fn builder_normalizes_every_collection() {
        let manifest = sample();
        assert_eq!(
            manifest
                .modules
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            manifest
                .packages
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
        assert_eq!(
            manifest.packages[0].rume_version_req.as_deref(),
            Some("^0.1.0")
        );
        assert_eq!(
            manifest
                .routes
                .iter()
                .map(|r| format!("{} {}", r.method, r.path))
                .collect::<Vec<_>>(),
            ["GET /a", "POST /a", "GET /z"]
        );
        assert_eq!(
            manifest
                .config
                .iter()
                .map(|c| c.key.as_str())
                .collect::<Vec<_>>(),
            ["a.key", "z.key"]
        );
        assert_eq!(
            manifest
                .tasks
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "z"]
        );
        assert_eq!(manifest.capabilities, ["graphql", "grpc"]);
    }

    #[test]
    fn duplicate_module_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .module(ModuleEntry::new("a"))
            .module(ModuleEntry::new("a"))
            .build()
            .expect_err("duplicate");
        assert!(matches!(
            err,
            ManifestError::Duplicate { kind: "module", .. }
        ));
    }

    #[test]
    fn duplicate_package_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .package(PackageEntry::new("billing", "1.0.0"))
            .package(PackageEntry::new("billing", "2.0.0"))
            .build()
            .expect_err("duplicate package");
        assert!(matches!(
            err,
            ManifestError::Duplicate {
                kind: "package",
                ..
            }
        ));
    }

    #[test]
    fn package_without_version_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .package(PackageEntry::new("billing", ""))
            .build()
            .expect_err("empty version");
        assert!(matches!(
            err,
            ManifestError::Invalid {
                field: "packages[].version",
                ..
            }
        ));
    }

    #[test]
    fn missing_dependency_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .module(ModuleEntry::new("a").depends_on("missing"))
            .build()
            .expect_err("missing dependency");
        assert!(matches!(err, ManifestError::MissingDependency { .. }));
    }

    #[test]
    fn self_dependency_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .module(ModuleEntry::new("a").depends_on("a"))
            .build()
            .expect_err("self dependency");
        assert!(matches!(err, ManifestError::Invalid { .. }));
    }

    #[test]
    fn transitive_dependency_cycle_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .module(ModuleEntry::new("a").depends_on("b"))
            .module(ModuleEntry::new("b").depends_on("a"))
            .build()
            .expect_err("transitive cycle");
        assert!(matches!(err, ManifestError::Invalid { .. }), "{err:?}");
    }

    #[test]
    fn from_json_rejects_oversized_input() {
        let oversized = " ".repeat(DEFAULT_MAX_BYTES + 1);
        let err = Manifest::from_json(&oversized).expect_err("oversized");
        assert!(matches!(
            err,
            ManifestError::TooLarge {
                limit: DEFAULT_MAX_BYTES
            }
        ));
    }

    #[test]
    fn duplicate_route_is_rejected() {
        let err = ManifestBuilder::new(ProjectInfo::new("app"))
            .route(RouteEntry::new("GET", "/a"))
            .route(RouteEntry::new("GET", "/a"))
            .build()
            .expect_err("duplicate route");
        assert!(matches!(
            err,
            ManifestError::Duplicate { kind: "route", .. }
        ));
    }

    #[test]
    fn unsupported_schema_major_is_rejected() {
        let mut manifest = Manifest::new(ProjectInfo::new("app"));
        manifest.schema_version = "2.0.0".to_string();
        let err = manifest.validate().expect_err("unsupported");
        assert!(matches!(
            err,
            ManifestError::UnsupportedSchemaVersion {
                found: 2,
                expected: 1
            }
        ));
    }

    #[test]
    fn section_projection_matches_full_manifest() {
        let manifest = sample();
        let routes = manifest
            .section_json(ManifestSection::Routes)
            .expect("section");
        assert_eq!(routes, serde_json::to_value(&manifest.routes).unwrap());

        let packages = manifest
            .section_json(ManifestSection::Packages)
            .expect("packages section");
        assert_eq!(packages, serde_json::to_value(&manifest.packages).unwrap());
    }

    #[test]
    fn empty_packages_are_omitted_from_json() {
        let manifest = Manifest::new(ProjectInfo::new("app"));
        let json = manifest.to_json().expect("json");
        assert!(!json.contains("\"packages\""));
    }

    #[test]
    fn size_cap_is_enforced() {
        let manifest = sample();
        let err = manifest.to_json_with_limit(8).expect_err("must exceed cap");
        assert!(matches!(err, ManifestError::TooLarge { limit: 8 }));
    }

    #[test]
    fn json_round_trip_preserves_manifest() {
        let manifest = sample();
        let json = manifest.to_json().expect("json");
        let parsed = Manifest::from_json(&json).expect("round trip");
        assert_eq!(parsed, manifest);
    }

    #[test]
    fn section_names_round_trip() {
        for section in ManifestSection::ALL {
            assert_eq!(
                ManifestSection::from_str(section.as_str()).expect("known"),
                *section
            );
        }
        assert!(ManifestSection::from_str("nope").is_err());
    }
}
