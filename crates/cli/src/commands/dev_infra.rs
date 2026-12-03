//! Local infrastructure provisioning for `rume dev`.
//!
//! Derives an [`InfraPlan`] from the resolved environment, probes configured
//! endpoints with a bounded TCP connect, and either reuses what is already
//! reachable or starts isolated Docker containers through
//! `testcontainers-modules`. Every project path plus git branch gets its own
//! namespace so two worktrees never share ports or data.
//!
//! State (endpoints and container ids, never credentials) lives in
//! `.rume/dev/<namespace>.json` with mode `0600` on Unix. Connection URLs are
//! passed to supervised children through their environment only.
//!
//! Namespaces that have not been touched for [`DEFAULT_STALE_AFTER`] are
//! swept on the next managed run: their containers are stopped through the
//! runtime seam before the state file is removed. The active namespace is
//! never swept, and corrupt state files are reported and left alone.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use testcontainers_modules::testcontainers::core::client::docker_client_instance;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, Image, ImageExt};
use testcontainers_modules::{
    mysql::Mysql, nats::Nats, postgres::Postgres, rabbitmq::RabbitMq, redis::Redis,
};

/// Directory (relative to the project root) holding per-namespace dev state.
pub const STATE_DIR: &str = ".rume/dev";

/// Bound applied to endpoint probes so a dead host cannot stall startup.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Retention for inactive dev namespaces before they are swept (7 days).
pub const DEFAULT_STALE_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A boxed, sendable future used by the infra traits so they stay object-safe.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How `rume dev` should obtain local infrastructure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum InfraMode {
    /// Reuse reachable services, otherwise start Docker, otherwise fall back locally.
    #[default]
    Auto,
    /// Require Docker-backed services; fail closed when Docker is unavailable.
    Docker,
    /// Never start or probe anything; use the environment as-is.
    None,
}

impl InfraMode {
    /// Stable lowercase name used in logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Docker => "docker",
            Self::None => "none",
        }
    }
}

/// Parses `--stale-after` values: `7d`, `24h`, `90m`, `30s`, or plain seconds.
///
/// Only integer amounts with an optional `s`, `m`, `h`, or `d` suffix are
/// accepted; fractional or negative values are rejected.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    let value = value.trim();
    let split = value
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, suffix) = value.split_at(split);
    if digits.is_empty() {
        return Err(format!(
            "invalid duration '{value}': expected a value like 7d, 24h, 90m, or seconds"
        ));
    }
    let amount: u64 = digits
        .parse()
        .map_err(|_| format!("invalid duration '{value}': number is too large"))?;
    let multiplier = match suffix.to_ascii_lowercase().as_str() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => {
            return Err(format!(
                "invalid duration '{value}': expected suffix s, m, h, or d"
            ));
        }
    };
    let seconds = amount
        .checked_mul(multiplier)
        .ok_or_else(|| format!("invalid duration '{value}': overflows"))?;
    Ok(Duration::from_secs(seconds))
}

/// A local service the application may need.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceKind {
    /// PostgreSQL database.
    Postgres,
    /// MySQL/MariaDB database.
    Mysql,
    /// Embedded SQLite database.
    Sqlite,
    /// Redis cache/locks.
    Redis,
    /// NATS broker.
    Nats,
    /// RabbitMQ broker.
    RabbitMq,
}

impl ServiceKind {
    /// Stable lowercase name used in state files, labels, and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
            Self::Sqlite => "sqlite",
            Self::Redis => "redis",
            Self::Nats => "nats",
            Self::RabbitMq => "rabbitmq",
        }
    }

    /// Environment variable this service populates for child processes.
    pub fn env_var(self) -> &'static str {
        match self {
            Self::Postgres | Self::Mysql | Self::Sqlite => "DATABASE_URL",
            Self::Redis => "REDIS_URL",
            Self::Nats => "NATS_URL",
            Self::RabbitMq => "RABBITMQ_URL",
        }
    }

    /// Whether this service is the application database.
    pub fn is_database(self) -> bool {
        matches!(self, Self::Postgres | Self::Mysql | Self::Sqlite)
    }

    /// Container-internal port for Docker-backed services.
    fn container_port(self) -> Option<u16> {
        match self {
            Self::Postgres => Some(5432),
            Self::Mysql => Some(3306),
            Self::Redis => Some(6379),
            Self::Nats => Some(4222),
            Self::RabbitMq => Some(5672),
            Self::Sqlite => None,
        }
    }
}

/// A parsed `host:port` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Hostname or IP address.
    pub host: String,
    /// TCP port.
    pub port: u16,
}

impl Endpoint {
    /// Parses a connection URL, applying the scheme's default port.
    pub fn parse_url(url: &str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        let default_port = default_port_for_scheme(scheme)?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        if host_port.is_empty() {
            return None;
        }

        if let Some(rest) = host_port.strip_prefix('[') {
            let (host, after) = rest.split_once(']')?;
            let port = match after.strip_prefix(':') {
                Some(port) if !port.is_empty() => port.parse().ok()?,
                _ => default_port,
            };
            return Some(Self {
                host: host.to_string(),
                port,
            });
        }

        match host_port.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() => Some(Self {
                host: host.to_string(),
                port: port.parse().ok()?,
            }),
            _ => Some(Self {
                host: host_port.to_string(),
                port: default_port,
            }),
        }
    }

    /// Parses the `host:port` form stored in state files.
    pub fn parse_host_port(value: &str) -> Option<Self> {
        let (host, port) = value.rsplit_once(':')?;
        let host = host.trim_matches(['[', ']']);
        if host.is_empty() {
            return None;
        }
        Some(Self {
            host: host.to_string(),
            port: port.parse().ok()?,
        })
    }

    /// Host formatted for embedding in a URL (IPv6 gets brackets).
    fn host_for_url(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" => Some(5432),
        "mysql" | "mariadb" => Some(3306),
        "redis" | "rediss" => Some(6379),
        "nats" => Some(4222),
        "amqp" | "amqps" | "rabbitmq" => Some(5672),
        _ => None,
    }
}

/// One service in the derived plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfraService {
    /// Service kind.
    pub kind: ServiceKind,
    /// Whether the application is expected to need this service.
    pub required: bool,
    /// Environment variable populated for children.
    pub env_var: &'static str,
    /// Endpoint parsed from the configured URL, when there is one.
    pub endpoint: Option<Endpoint>,
    /// Whether the environment already configured this service.
    pub configured: bool,
}

impl InfraService {
    fn new(kind: ServiceKind, configured: bool, endpoint: Option<Endpoint>) -> Self {
        Self {
            kind,
            required: true,
            env_var: kind.env_var(),
            endpoint,
            configured,
        }
    }
}

/// What the resolved environment says the dev stack needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfraPlan {
    /// Database first, then configured brokers in a stable order.
    pub services: Vec<InfraService>,
}

impl InfraPlan {
    /// Derives a plan from a key lookup (environment values or config).
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let get = |key: &str, lookup: &mut F| {
            lookup(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };

        let database_url = get("DATABASE_URL", &mut lookup);
        let database_kind = match database_url.as_deref() {
            Some(url) if url.starts_with("postgres://") || url.starts_with("postgresql://") => {
                ServiceKind::Postgres
            }
            Some(url) if url.starts_with("mysql://") || url.starts_with("mariadb://") => {
                ServiceKind::Mysql
            }
            _ => ServiceKind::Sqlite,
        };
        let database_endpoint = database_url.as_deref().and_then(Endpoint::parse_url);

        let mut services = vec![InfraService::new(
            database_kind,
            database_url.is_some(),
            database_endpoint,
        )];

        for (env_var, kind) in [
            ("REDIS_URL", ServiceKind::Redis),
            ("NATS_URL", ServiceKind::Nats),
            ("RABBITMQ_URL", ServiceKind::RabbitMq),
        ] {
            if let Some(url) = get(env_var, &mut lookup) {
                services.push(InfraService::new(kind, true, Endpoint::parse_url(&url)));
            }
        }

        Self { services }
    }

    /// The database service.
    pub fn database(&self) -> Option<&InfraService> {
        self.services
            .iter()
            .find(|service| service.kind.is_database())
    }

    /// A service of the given kind.
    #[cfg(test)]
    pub fn service(&self, kind: ServiceKind) -> Option<&InfraService> {
        self.services.iter().find(|service| service.kind == kind)
    }
}

/// Probes an endpoint with a bounded TCP connect.
pub async fn probe_endpoint(endpoint: &Endpoint, timeout: Duration) -> bool {
    let lookup = tokio::time::timeout(
        timeout,
        tokio::net::lookup_host((endpoint.host.as_str(), endpoint.port)),
    )
    .await;
    let Ok(Ok(mut addrs)) = lookup else {
        return false;
    };
    let Some(addr) = addrs.next() else {
        return false;
    };
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// FNV-1a, used for stable namespace hashes independent of the Rust version.
struct Fnv1a(u64);

impl Fnv1a {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

/// Stable namespace for a project path and git branch.
///
/// Two worktrees or two branches of the same repository hash differently, and
/// repeated calls with the same inputs are identical.
pub fn namespace_for(project_root: &Path, branch: Option<&str>) -> String {
    let canonical = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let mut hash = Fnv1a::new();
    hash.write(canonical.to_string_lossy().as_bytes());
    if let Some(branch) = branch {
        hash.write(b"\0");
        hash.write(branch.as_bytes());
    }
    format!("{:016x}", hash.finish())
}

/// Detects the current git branch, falling back to `git rev-parse`.
pub fn detect_branch(project_root: &Path) -> Option<String> {
    read_git_head(project_root).or_else(|| git_branch(project_root))
}

fn read_git_head(project_root: &Path) -> Option<String> {
    let dot_git = project_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let contents = fs::read_to_string(&dot_git).ok()?;
        let path = contents.trim().strip_prefix("gitdir:")?.trim();
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            project_root.join(path)
        }
    } else {
        return None;
    };

    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        return reference
            .strip_prefix("refs/heads/")
            .map(str::to_string)
            .or_else(|| Some(reference.to_string()));
    }
    // Detached HEAD: use the short commit id so the namespace stays distinct.
    (!head.is_empty()).then(|| head.chars().take(12).collect())
}

fn git_branch(project_root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
}

/// Where a service came from during provisioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceSource {
    /// An already-running service was reused.
    Reused,
    /// A Docker container was started.
    Started,
    /// Nothing was available; the local fallback is in use.
    Fallback,
    /// `--infra none` deliberately skipped the service.
    Skipped,
}

impl ServiceSource {
    /// Stable lowercase label for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reused => "reused",
            Self::Started => "started",
            Self::Fallback => "fallback",
            Self::Skipped => "skipped",
        }
    }
}

/// One service as provisioned for this run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisionedService {
    /// Service kind.
    pub kind: ServiceKind,
    /// Environment variable it populates.
    pub env_var: String,
    /// Where it came from.
    pub source: ServiceSource,
    /// Reachable endpoint, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Docker container id, when one was started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_id: Option<String>,
}

/// Result of provisioning: environment overrides, service sources, warnings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfraOutcome {
    /// Environment variables to inject into migrations and children.
    pub env: BTreeMap<String, String>,
    /// Per-service outcome in plan order.
    pub services: Vec<ProvisionedService>,
    /// Loud fallback/remediation messages.
    pub warnings: Vec<String>,
}

/// Persistent per-namespace infrastructure state.
///
/// Only endpoints and container ids are stored: credentials are never written
/// to the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfraState {
    /// State schema version.
    pub version: u32,
    /// Namespace this state belongs to.
    pub namespace: String,
    /// Provisioning mode used.
    pub mode: InfraMode,
    /// RFC 3339 timestamp of the last write.
    pub updated_at: String,
    /// Provisioned services.
    pub services: Vec<ProvisionedService>,
}

impl InfraState {
    /// Loads state from disk.
    pub fn load(path: &Path) -> io::Result<Self> {
        let bytes = fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }
}

/// Path of the namespace state file.
pub fn state_path(project_root: &Path, namespace: &str) -> PathBuf {
    project_root
        .join(STATE_DIR)
        .join(format!("{namespace}.json"))
}

/// Path of the namespace SQLite fallback database.
pub fn sqlite_path(project_root: &Path, namespace: &str) -> PathBuf {
    project_root
        .join(STATE_DIR)
        .join(format!("{namespace}.sqlite"))
}

/// Writes state atomically enough for dev use, forcing owner-only permissions.
pub fn write_state(path: &Path, state: &InfraState) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;

    let mut options = fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;

    // Why: `mode` only applies at creation; tighten an existing file too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    file.write_all(&json)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

/// Removes a file if it exists, treating a missing file as success.
fn remove_if_exists(path: &Path) -> Result<(), InfraError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(InfraError::StateCleanup {
            path: path.to_path_buf(),
            message: err.to_string(),
        }),
    }
}

/// Why a namespace survived a stale sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcReason {
    /// It belongs to the current run.
    Active,
    /// Its state is newer than the retention window.
    Fresh,
    /// Its state file is not valid JSON.
    Corrupt,
    /// Neither `updated_at` nor the file mtime could be read.
    UnknownAge,
    /// Containers could not be stopped, so state is kept for a retry.
    TeardownFailed,
    /// The state file or its local database could not be removed.
    RemoveFailed,
}

/// A namespace left in place by a stale sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptNamespace {
    /// Namespace name (the state file stem).
    pub namespace: String,
    /// Why it was kept.
    pub reason: GcReason,
}

/// Outcome of a stale-namespace sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Namespaces whose containers were stopped and state removed.
    pub removed: Vec<String>,
    /// Namespaces left in place.
    pub kept: Vec<KeptNamespace>,
    /// Diagnostics for corrupt state, failed teardown, or unreadable state.
    pub warnings: Vec<String>,
}

impl GcReport {
    fn keep(&mut self, namespace: impl Into<String>, reason: GcReason) {
        self.kept.push(KeptNamespace {
            namespace: namespace.into(),
            reason,
        });
    }
}

/// Whether `rume dev` should sweep stale namespaces for this run.
///
/// The sweep never touches the active namespace. It is skipped when the run
/// does not manage infrastructure (`--infra none`) or was asked to keep
/// containers alive (`--keep`), so those flags retain their meaning.
pub fn should_gc(mode: InfraMode, keep: bool) -> bool {
    mode != InfraMode::None && !keep
}

/// Removes namespaces whose state has not changed within `stale_after`.
///
/// Containers recorded in a stale state file are stopped through `runtime`
/// before the state file and its local SQLite fallback are deleted. Corrupt
/// state files, unreadable ages, and teardown failures are reported and kept
/// for a later run; the active namespace is never removed.
///
/// `now` is injected so the sweep is deterministic under a test clock.
pub async fn gc_stale_namespaces<R: ContainerRuntime>(
    state_dir: &Path,
    active_namespace: &str,
    stale_after: Duration,
    mut runtime: R,
    now: DateTime<Utc>,
) -> GcReport {
    let mut report = GcReport::default();
    let entries = match fs::read_dir(state_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return report,
        Err(err) => {
            report
                .warnings
                .push(format!("failed to scan {}: {err}", state_dir.display()));
            return report;
        }
    };

    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    paths.sort();

    for path in paths {
        let namespace = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_string();
        if namespace.is_empty() {
            continue;
        }

        let state = match InfraState::load(&path) {
            Ok(state) => state,
            Err(err) => {
                report.warnings.push(format!(
                    "skipping corrupt dev state {}: {err}",
                    path.display()
                ));
                report.keep(namespace, GcReason::Corrupt);
                continue;
            }
        };
        if namespace == active_namespace || state.namespace == active_namespace {
            report.keep(namespace, GcReason::Active);
            continue;
        }

        let Some(updated) = state_updated_at(&path, &state) else {
            report.warnings.push(format!(
                "skipping dev state {}: no usable timestamp",
                path.display()
            ));
            report.keep(namespace, GcReason::UnknownAge);
            continue;
        };
        if !is_stale(now, updated, stale_after) {
            report.keep(namespace, GcReason::Fresh);
            continue;
        }

        for service in &state.services {
            if let Some(container_id) = &service.container_id {
                runtime.adopt(container_id.clone());
            }
        }
        if let Err(err) = runtime.stop_all().await {
            report.warnings.push(format!(
                "failed to stop containers for stale namespace {namespace}: {err}"
            ));
            report.keep(namespace, GcReason::TeardownFailed);
            continue;
        }

        let sqlite = path.with_extension("sqlite");
        if sqlite.exists()
            && let Err(err) = fs::remove_file(&sqlite)
        {
            report.warnings.push(format!(
                "failed to remove dev database {}: {err}",
                sqlite.display()
            ));
            report.keep(namespace, GcReason::RemoveFailed);
            continue;
        }
        if let Err(err) = fs::remove_file(&path) {
            report.warnings.push(format!(
                "failed to remove dev state {}: {err}",
                path.display()
            ));
            report.keep(namespace, GcReason::RemoveFailed);
            continue;
        }
        report.removed.push(namespace);
    }

    report
}

fn state_updated_at(path: &Path, state: &InfraState) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(state.updated_at.trim())
        .ok()
        .map(|at| at.with_timezone(&Utc))
        .or_else(|| {
            fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .map(DateTime::<Utc>::from)
        })
}

fn is_stale(now: DateTime<Utc>, updated: DateTime<Utc>, stale_after: Duration) -> bool {
    now.signed_duration_since(updated)
        .to_std()
        .is_ok_and(|age| age >= stale_after)
}

/// Errors from infrastructure provisioning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InfraError {
    /// Docker was required but is not available.
    DockerUnavailable {
        /// Service that triggered the requirement.
        service: ServiceKind,
    },
    /// A container failed to start.
    StartFailed {
        /// Service that failed.
        service: ServiceKind,
        /// Underlying error.
        message: String,
    },
    /// State could not be persisted.
    StateFile {
        /// State path.
        path: PathBuf,
        /// Underlying error.
        message: String,
    },
    /// State could not be removed.
    StateCleanup {
        /// State path.
        path: PathBuf,
        /// Underlying error.
        message: String,
    },
    /// A previous namespace could not be torn down.
    TeardownFailed {
        /// Namespace being torn down.
        namespace: String,
        /// Underlying error.
        message: String,
    },
}

impl fmt::Display for InfraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DockerUnavailable { service } => write!(
                f,
                "Docker is required for {} but is unavailable; start Docker or use --infra auto/none",
                service.as_str()
            ),
            Self::StartFailed { service, message } => {
                write!(f, "failed to start {}: {message}", service.as_str())
            }
            Self::StateFile { path, message } => {
                write!(
                    f,
                    "failed to write infra state {}: {message}",
                    path.display()
                )
            }
            Self::StateCleanup { path, message } => {
                write!(
                    f,
                    "failed to remove infra state {}: {message}",
                    path.display()
                )
            }
            Self::TeardownFailed { namespace, message } => {
                write!(
                    f,
                    "failed to tear down dev namespace {namespace}: {message}"
                )
            }
        }
    }
}

impl std::error::Error for InfraError {}

/// A container that was started for this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedService {
    /// Host endpoint.
    pub endpoint: Endpoint,
    /// Docker container id.
    pub container_id: String,
    /// Connection URL to inject.
    pub url: String,
}

/// Pluggable container backend so provisioning policy is testable without Docker.
pub trait ContainerRuntime: Send {
    /// Whether Docker is usable.
    fn available(&mut self) -> BoxFuture<'_, bool>;
    /// Starts a container for `service`.
    fn start(
        &mut self,
        service: &InfraService,
        namespace: &str,
    ) -> BoxFuture<'_, Result<StartedService, String>>;
    /// Takes ownership of a container left running by a previous `--keep` run.
    fn adopt(&mut self, container_id: String);
    /// Removes every container this run owns, returning a combined error when
    /// any container could not be removed.
    fn stop_all(&mut self) -> BoxFuture<'_, Result<(), String>>;
    /// Leaves every container running (`--keep`).
    fn keep_all(&mut self) -> BoxFuture<'_, ()>;
}

/// Infrastructure that can be provisioned and shut down.
pub trait DevInfra: Send {
    /// Starts or reuses services and returns the environment to inject.
    fn provision(&mut self) -> BoxFuture<'_, Result<InfraOutcome, InfraError>>;
    /// Releases services unless the run was configured to keep them.
    fn shutdown(&mut self) -> BoxFuture<'_, Result<(), InfraError>>;
}

/// Plan-driven provisioning over a [`ContainerRuntime`].
pub struct PlannedInfra<R: ContainerRuntime> {
    plan: InfraPlan,
    mode: InfraMode,
    namespace: String,
    state_path: PathBuf,
    sqlite_path: PathBuf,
    runtime: R,
    keep: bool,
    fresh: bool,
    probe_timeout: Duration,
}

impl<R: ContainerRuntime> PlannedInfra<R> {
    /// Creates a provisioning session.
    pub fn new(
        plan: InfraPlan,
        mode: InfraMode,
        namespace: impl Into<String>,
        state_path: PathBuf,
        sqlite_path: PathBuf,
        runtime: R,
        keep: bool,
    ) -> Self {
        Self {
            plan,
            mode,
            namespace: namespace.into(),
            state_path,
            sqlite_path,
            runtime,
            keep,
            fresh: false,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    /// Overrides the endpoint probe bound (tests use a short bound).
    #[cfg(test)]
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    /// Discards this namespace's previous state and containers before provisioning.
    pub fn with_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }

    /// Stops every container recorded for this namespace and removes its state.
    ///
    /// Fails closed: when teardown fails the state file is kept so a later run
    /// can retry instead of leaking orphaned containers.
    async fn discard(&mut self) -> Result<(), InfraError> {
        // Why: the state path is authoritative for this namespace; adopt every
        // recorded container even if the file's namespace field is stale.
        if let Ok(state) = InfraState::load(&self.state_path) {
            for service in state.services {
                if let Some(container_id) = service.container_id {
                    self.runtime.adopt(container_id);
                }
            }
        }
        self.runtime
            .stop_all()
            .await
            .map_err(|message| InfraError::TeardownFailed {
                namespace: self.namespace.clone(),
                message,
            })?;
        remove_if_exists(&self.sqlite_path)?;
        remove_if_exists(&self.state_path)
    }

    fn record(
        service: &InfraService,
        source: ServiceSource,
        endpoint: Option<&Endpoint>,
        container_id: Option<String>,
    ) -> ProvisionedService {
        ProvisionedService {
            kind: service.kind,
            env_var: service.env_var.to_string(),
            source,
            endpoint: endpoint.map(ToString::to_string),
            container_id,
        }
    }
}

impl PlannedInfra<DockerRuntime> {
    /// Creates a Docker-backed session rooted at `project_root`.
    pub fn docker(
        plan: InfraPlan,
        mode: InfraMode,
        project_root: &Path,
        namespace: String,
        keep: bool,
    ) -> Self {
        Self::new(
            plan,
            mode,
            &namespace,
            state_path(project_root, &namespace),
            sqlite_path(project_root, &namespace),
            DockerRuntime::new(),
            keep,
        )
    }
}

impl<R: ContainerRuntime> DevInfra for PlannedInfra<R> {
    fn provision(&mut self) -> BoxFuture<'_, Result<InfraOutcome, InfraError>> {
        Box::pin(async move {
            if self.fresh {
                self.discard().await?;
            }

            let database_kind = self
                .plan
                .database()
                .map(|service| service.kind)
                .unwrap_or(ServiceKind::Sqlite);

            let mut docker_available: Option<bool> = None;
            let needs_container = self
                .plan
                .services
                .iter()
                .any(|service| service.kind != ServiceKind::Sqlite);
            if self.mode == InfraMode::Docker && needs_container {
                let available = self.runtime.available().await;
                docker_available = Some(available);
                if !available {
                    return Err(InfraError::DockerUnavailable {
                        service: database_kind,
                    });
                }
            }

            let previous = InfraState::load(&self.state_path)
                .ok()
                .filter(|state| state.namespace == self.namespace);
            let mut outcome = InfraOutcome::default();

            for service in self.plan.services.clone() {
                if self.mode == InfraMode::None {
                    outcome.services.push(Self::record(
                        &service,
                        ServiceSource::Skipped,
                        None,
                        None,
                    ));
                    continue;
                }

                if service.kind == ServiceKind::Sqlite {
                    if service.configured {
                        outcome.services.push(Self::record(
                            &service,
                            ServiceSource::Reused,
                            None,
                            None,
                        ));
                    } else {
                        outcome.env.insert(
                            "DATABASE_URL".to_string(),
                            format!("sqlite://{}", self.sqlite_path.display()),
                        );
                        outcome.warnings.push(format!(
                            "DATABASE_URL is not set; using local SQLite at {}",
                            self.sqlite_path.display()
                        ));
                        outcome.services.push(Self::record(
                            &service,
                            ServiceSource::Fallback,
                            None,
                            None,
                        ));
                    }
                    continue;
                }

                // 1. Reuse a configured endpoint that answers.
                let mut reused = false;
                if let Some(endpoint) = &service.endpoint
                    && probe_endpoint(endpoint, self.probe_timeout).await
                {
                    outcome.services.push(Self::record(
                        &service,
                        ServiceSource::Reused,
                        Some(endpoint),
                        None,
                    ));
                    reused = true;
                }
                if reused {
                    continue;
                }

                // 2. Reuse a container kept alive by a previous `--keep` run.
                let previous_service = previous.as_ref().and_then(|state| {
                    state
                        .services
                        .iter()
                        .find(|entry| {
                            entry.kind == service.kind && entry.source == ServiceSource::Started
                        })
                        .cloned()
                });
                if let Some(previous_service) = previous_service {
                    let endpoint = previous_service
                        .endpoint
                        .as_deref()
                        .and_then(Endpoint::parse_host_port);
                    if let Some(endpoint) = endpoint
                        && probe_endpoint(&endpoint, self.probe_timeout).await
                    {
                        outcome.env.insert(
                            service.env_var.to_string(),
                            url_for_endpoint(service.kind, &endpoint),
                        );
                        let container_id = previous_service.container_id;
                        if let Some(container_id) = &container_id {
                            self.runtime.adopt(container_id.clone());
                        }
                        outcome.services.push(Self::record(
                            &service,
                            ServiceSource::Reused,
                            Some(&endpoint),
                            container_id,
                        ));
                        continue;
                    }
                }

                // 3. Start a container when Docker is usable.
                if docker_available.is_none() {
                    docker_available = Some(self.runtime.available().await);
                }
                if docker_available == Some(true) {
                    match self.runtime.start(&service, &self.namespace).await {
                        Ok(started) => {
                            outcome.env.insert(service.env_var.to_string(), started.url);
                            outcome.services.push(Self::record(
                                &service,
                                ServiceSource::Started,
                                Some(&started.endpoint),
                                Some(started.container_id),
                            ));
                        }
                        Err(message) => {
                            // Fail closed and never leave half an environment behind.
                            let teardown = self.runtime.stop_all().await;
                            let message = match teardown {
                                Ok(()) => message,
                                Err(teardown) => format!(
                                    "{message}; also failed to stop containers started by this run: {teardown}"
                                ),
                            };
                            return Err(InfraError::StartFailed {
                                service: service.kind,
                                message,
                            });
                        }
                    }
                    continue;
                }

                // 4. Loud local fallback.
                if service.kind.is_database() {
                    outcome.env.insert(
                        "DATABASE_URL".to_string(),
                        format!("sqlite://{}", self.sqlite_path.display()),
                    );
                    outcome.warnings.push(format!(
                        "could not reach the configured database and Docker is unavailable; \
                         falling back to SQLite at {}",
                        self.sqlite_path.display()
                    ));
                } else {
                    outcome.warnings.push(format!(
                        "{} is unreachable and Docker is unavailable; \
                         the application must use its in-memory fallback",
                        service.env_var
                    ));
                }
                outcome
                    .services
                    .push(Self::record(&service, ServiceSource::Fallback, None, None));
            }

            let state = InfraState {
                version: 1,
                namespace: self.namespace.clone(),
                mode: self.mode,
                updated_at: rume::now().to_rfc3339(),
                services: outcome.services.clone(),
            };
            write_state(&self.state_path, &state).map_err(|err| InfraError::StateFile {
                path: self.state_path.clone(),
                message: err.to_string(),
            })?;

            Ok(outcome)
        })
    }

    fn shutdown(&mut self) -> BoxFuture<'_, Result<(), InfraError>> {
        Box::pin(async move {
            if self.keep {
                self.runtime.keep_all().await;
                Ok(())
            } else {
                self.runtime
                    .stop_all()
                    .await
                    .map_err(|message| InfraError::TeardownFailed {
                        namespace: self.namespace.clone(),
                        message,
                    })?;
                remove_if_exists(&self.state_path)
            }
        })
    }
}

/// Connection URL used for endpoints this CLI provisioned itself.
///
/// Credentials are fixed local-development values, never secrets.
pub fn url_for_endpoint(kind: ServiceKind, endpoint: &Endpoint) -> String {
    let host = endpoint.host_for_url();
    let port = endpoint.port;
    match kind {
        ServiceKind::Postgres => format!("postgres://rume:rume@{host}:{port}/rume"),
        ServiceKind::Mysql => format!("mysql://root@{host}:{port}/test"),
        ServiceKind::Redis => format!("redis://{host}:{port}"),
        ServiceKind::Nats => format!("nats://{host}:{port}"),
        ServiceKind::RabbitMq => format!("amqp://guest:guest@{host}:{port}"),
        ServiceKind::Sqlite => String::new(),
    }
}

enum ContainerHandle {
    Postgres(ContainerAsync<Postgres>),
    Mysql(ContainerAsync<Mysql>),
    Redis(ContainerAsync<Redis>),
    Nats(ContainerAsync<Nats>),
    RabbitMq(ContainerAsync<RabbitMq>),
}

impl ContainerHandle {
    async fn remove(self) -> Result<(), String> {
        let result = match self {
            Self::Postgres(container) => container.rm().await,
            Self::Mysql(container) => container.rm().await,
            Self::Redis(container) => container.rm().await,
            Self::Nats(container) => container.rm().await,
            Self::RabbitMq(container) => container.rm().await,
        };
        result.map_err(|err| format!("failed to remove dev container: {err}"))
    }
}

/// Real Docker-backed runtime using the workspace `testcontainers-modules` dependency.
#[derive(Default)]
pub struct DockerRuntime {
    handles: Vec<ContainerHandle>,
    adopted: Vec<String>,
    available: Option<bool>,
}

impl DockerRuntime {
    /// Creates an empty runtime.
    pub fn new() -> Self {
        Self::default()
    }
}

async fn container_endpoint<I: Image>(
    container: &ContainerAsync<I>,
    port: u16,
) -> Result<Endpoint, String> {
    let host = container
        .get_host()
        .await
        .map_err(|err| format!("failed to resolve container host: {err}"))?;
    let port = container
        .get_host_port_ipv4(port)
        .await
        .map_err(|err| format!("failed to resolve container port: {err}"))?;
    Ok(Endpoint {
        host: host.to_string(),
        port,
    })
}

impl ContainerRuntime for DockerRuntime {
    fn available(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            if let Some(available) = self.available {
                return available;
            }
            let available = docker_client_instance().await.is_ok();
            self.available = Some(available);
            available
        })
    }

    fn start(
        &mut self,
        service: &InfraService,
        namespace: &str,
    ) -> BoxFuture<'_, Result<StartedService, String>> {
        let service = service.clone();
        let namespace = namespace.to_string();
        Box::pin(async move {
            let kind = service.kind;
            let port = kind
                .container_port()
                .ok_or_else(|| format!("{} does not run in a container", kind.as_str()))?;
            let labels = [
                ("rume.dev.namespace", namespace),
                ("rume.dev.service", kind.as_str().to_string()),
            ];

            let (endpoint, container_id, handle) = match kind {
                ServiceKind::Postgres => {
                    let container = Postgres::default()
                        .with_db_name("rume")
                        .with_user("rume")
                        .with_password("rume")
                        .with_label(labels[0].0, labels[0].1.clone())
                        .with_label(labels[1].0, labels[1].1.clone())
                        .start()
                        .await
                        .map_err(|err| format!("failed to start PostgreSQL container: {err}"))?;
                    let endpoint = container_endpoint(&container, port).await?;
                    let id = container.id().to_string();
                    (endpoint, id, ContainerHandle::Postgres(container))
                }
                ServiceKind::Mysql => {
                    let container = Mysql::default()
                        .with_label(labels[0].0, labels[0].1.clone())
                        .with_label(labels[1].0, labels[1].1.clone())
                        .start()
                        .await
                        .map_err(|err| format!("failed to start MySQL container: {err}"))?;
                    let endpoint = container_endpoint(&container, port).await?;
                    let id = container.id().to_string();
                    (endpoint, id, ContainerHandle::Mysql(container))
                }
                ServiceKind::Redis => {
                    let container = Redis::default()
                        .with_label(labels[0].0, labels[0].1.clone())
                        .with_label(labels[1].0, labels[1].1.clone())
                        .start()
                        .await
                        .map_err(|err| format!("failed to start Redis container: {err}"))?;
                    let endpoint = container_endpoint(&container, port).await?;
                    let id = container.id().to_string();
                    (endpoint, id, ContainerHandle::Redis(container))
                }
                ServiceKind::Nats => {
                    let container = Nats::default()
                        .with_label(labels[0].0, labels[0].1.clone())
                        .with_label(labels[1].0, labels[1].1.clone())
                        .start()
                        .await
                        .map_err(|err| format!("failed to start NATS container: {err}"))?;
                    let endpoint = container_endpoint(&container, port).await?;
                    let id = container.id().to_string();
                    (endpoint, id, ContainerHandle::Nats(container))
                }
                ServiceKind::RabbitMq => {
                    let container = RabbitMq::default()
                        .with_label(labels[0].0, labels[0].1.clone())
                        .with_label(labels[1].0, labels[1].1.clone())
                        .start()
                        .await
                        .map_err(|err| format!("failed to start RabbitMQ container: {err}"))?;
                    let endpoint = container_endpoint(&container, port).await?;
                    let id = container.id().to_string();
                    (endpoint, id, ContainerHandle::RabbitMq(container))
                }
                ServiceKind::Sqlite => unreachable!("SQLite never reaches the container runtime"),
            };

            let url = url_for_endpoint(kind, &endpoint);
            self.handles.push(handle);
            Ok(StartedService {
                endpoint,
                container_id,
                url,
            })
        })
    }

    fn adopt(&mut self, container_id: String) {
        self.adopted.push(container_id);
    }

    fn stop_all(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let mut errors = Vec::new();
            for handle in std::mem::take(&mut self.handles) {
                if let Err(err) = handle.remove().await {
                    errors.push(err);
                }
            }
            if !self.adopted.is_empty() {
                match docker_client_instance().await {
                    Ok(client) => {
                        for id in std::mem::take(&mut self.adopted) {
                            let options = testcontainers_modules::testcontainers::bollard::query_parameters::RemoveContainerOptionsBuilder::new()
                                .v(true)
                                .force(true)
                                .build();
                            if let Err(err) = client.remove_container(&id, Some(options)).await {
                                errors.push(format!("failed to remove container {id}: {err}"));
                            }
                        }
                    }
                    Err(err) => errors.push(format!(
                        "cannot reach Docker to remove kept containers: {err}"
                    )),
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                Err(errors.join("; "))
            }
        })
    }

    fn keep_all(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            // Why: `--keep` means the containers must outlive this process.
            // `ContainerAsync` removes containers on drop, so forget the handles
            // instead of dropping them; the state file records their endpoints.
            std::mem::forget(std::mem::take(&mut self.handles));
            self.adopted.clear();
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;

    use tempfile::TempDir;

    use super::*;

    fn plan_from(pairs: &[(&str, &str)]) -> InfraPlan {
        let values: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        InfraPlan::from_lookup(|key| values.get(key).cloned())
    }

    fn dead_endpoint() -> Endpoint {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        Endpoint {
            host: addr.ip().to_string(),
            port: addr.port(),
        }
    }

    #[derive(Clone)]
    struct FakeRuntime {
        available: bool,
        fail_stop: bool,
        endpoint: Endpoint,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl FakeRuntime {
        fn new(available: bool, endpoint: Endpoint) -> Self {
            Self {
                available,
                fail_stop: false,
                endpoint,
                log: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn failing_stop(available: bool, endpoint: Endpoint) -> Self {
            Self {
                fail_stop: true,
                ..Self::new(available, endpoint)
            }
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().expect("log").clone()
        }
    }

    impl ContainerRuntime for FakeRuntime {
        fn available(&mut self) -> BoxFuture<'_, bool> {
            let available = self.available;
            self.log.lock().expect("log").push("available".to_string());
            Box::pin(async move { available })
        }

        fn start(
            &mut self,
            service: &InfraService,
            _namespace: &str,
        ) -> BoxFuture<'_, Result<StartedService, String>> {
            let kind = service.kind;
            let endpoint = self.endpoint.clone();
            self.log
                .lock()
                .expect("log")
                .push(format!("start:{}", kind.as_str()));
            Box::pin(async move {
                Ok(StartedService {
                    url: url_for_endpoint(kind, &endpoint),
                    endpoint: endpoint.clone(),
                    container_id: "fake-container".to_string(),
                })
            })
        }

        fn adopt(&mut self, container_id: String) {
            self.log
                .lock()
                .expect("log")
                .push(format!("adopt:{container_id}"));
        }

        fn stop_all(&mut self) -> BoxFuture<'_, Result<(), String>> {
            self.log.lock().expect("log").push("stop_all".to_string());
            let fail = self.fail_stop;
            Box::pin(async move {
                if fail {
                    Err("fake teardown failure".to_string())
                } else {
                    Ok(())
                }
            })
        }

        fn keep_all(&mut self) -> BoxFuture<'_, ()> {
            self.log.lock().expect("log").push("keep_all".to_string());
            Box::pin(async {})
        }
    }

    fn make_infra(
        plan: InfraPlan,
        mode: InfraMode,
        runtime: FakeRuntime,
        keep: bool,
        dir: &TempDir,
    ) -> PlannedInfra<FakeRuntime> {
        PlannedInfra::new(
            plan,
            mode,
            "test-namespace",
            dir.path().join("state.json"),
            dir.path().join("fallback.sqlite"),
            runtime,
            keep,
        )
        .with_probe_timeout(Duration::from_millis(100))
    }

    #[test]
    fn plan_derives_database_and_configured_brokers() {
        let empty = plan_from(&[]);
        assert_eq!(empty.services.len(), 1);
        let database = empty.database().expect("database");
        assert_eq!(database.kind, ServiceKind::Sqlite);
        assert!(database.required);
        assert_eq!(database.env_var, "DATABASE_URL");
        assert!(!database.configured);

        let plan = plan_from(&[
            ("DATABASE_URL", "postgres://app:secret@localhost:5432/app"),
            ("REDIS_URL", "redis://127.0.0.1:6380"),
            ("NATS_URL", "nats://127.0.0.1"),
            ("RABBITMQ_URL", "amqp://guest:guest@127.0.0.1:5673"),
        ]);
        let kinds: Vec<ServiceKind> = plan.services.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            vec![
                ServiceKind::Postgres,
                ServiceKind::Redis,
                ServiceKind::Nats,
                ServiceKind::RabbitMq
            ]
        );
        assert_eq!(
            plan.service(ServiceKind::Redis)
                .and_then(|s| s.endpoint.as_ref())
                .map(|e| e.port),
            Some(6380)
        );
        assert_eq!(
            plan.service(ServiceKind::Nats)
                .and_then(|s| s.endpoint.as_ref())
                .map(|e| e.port),
            Some(4222)
        );

        let mysql = plan_from(&[("DATABASE_URL", "mysql://root@localhost/app")]);
        assert_eq!(
            mysql.database().map(|service| service.kind),
            Some(ServiceKind::Mysql)
        );
        let sqlite = plan_from(&[("DATABASE_URL", "sqlite://local.db")]);
        assert_eq!(
            sqlite.database().map(|service| service.kind),
            Some(ServiceKind::Sqlite)
        );
        assert!(sqlite.database().expect("database").configured);
    }

    #[test]
    fn endpoint_parsing_handles_defaults_credentials_and_ipv6() {
        assert_eq!(
            Endpoint::parse_url("postgres://user:pass@db.internal/app"),
            Some(Endpoint {
                host: "db.internal".to_string(),
                port: 5432
            })
        );
        assert_eq!(
            Endpoint::parse_url("redis://[::1]:6380/0"),
            Some(Endpoint {
                host: "::1".to_string(),
                port: 6380
            })
        );
        assert_eq!(
            Endpoint::parse_host_port("[::1]:6379"),
            Some(Endpoint {
                host: "::1".to_string(),
                port: 6379
            })
        );
        assert_eq!(Endpoint::parse_url("sqlite://local.db"), None);
    }

    #[tokio::test]
    async fn probe_is_bounded_and_detects_a_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let live = Endpoint {
            host: addr.ip().to_string(),
            port: addr.port(),
        };
        assert!(probe_endpoint(&live, Duration::from_millis(200)).await);
        assert!(!probe_endpoint(&dead_endpoint(), Duration::from_millis(200)).await);
    }

    #[test]
    fn namespace_is_stable_and_branch_sensitive() {
        let root = Path::new("/tmp/rume-namespace-test");
        let first = namespace_for(root, Some("main"));
        assert_eq!(first, namespace_for(root, Some("main")));
        assert_ne!(first, namespace_for(root, Some("feature/x")));
        assert_ne!(first, namespace_for(root, None));
        assert_ne!(
            namespace_for(root, Some("main")),
            namespace_for(Path::new("/tmp/rume-other"), Some("main"))
        );
    }

    #[test]
    fn branch_detection_reads_git_head() {
        let dir = TempDir::new().expect("temp dir");
        fs::create_dir_all(dir.path().join(".git")).expect("git dir");
        fs::write(
            dir.path().join(".git/HEAD"),
            "ref: refs/heads/feat/world-class-dx\n",
        )
        .expect("head");
        assert_eq!(
            detect_branch(dir.path()),
            Some("feat/world-class-dx".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_owner_only_even_when_it_already_exists() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join(".rume/dev/ns.json");
        fs::create_dir_all(path.parent().expect("parent")).expect("state dir");
        fs::write(&path, "{}").expect("loose file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");

        let state = InfraState {
            version: 1,
            namespace: "ns".to_string(),
            mode: InfraMode::Auto,
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            services: Vec::new(),
        };
        write_state(&path, &state).expect("write state");

        let mode = fs::metadata(&path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(InfraState::load(&path).expect("load"), state);
    }

    #[tokio::test]
    async fn auto_reuses_a_reachable_endpoint_without_starting_containers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let redis_url = format!("redis://{}:{}", addr.ip(), addr.port());
        let plan = plan_from(&[("REDIS_URL", redis_url.as_str())]);
        let runtime = FakeRuntime::new(false, dead_endpoint());
        let dir = TempDir::new().expect("temp dir");
        let mut infra = make_infra(plan, InfraMode::Auto, runtime.clone(), false, &dir);

        let outcome = infra.provision().await.expect("provision");
        let redis = outcome
            .services
            .iter()
            .find(|service| service.kind == ServiceKind::Redis)
            .expect("redis service");
        assert_eq!(redis.source, ServiceSource::Reused);
        assert!(!outcome.env.contains_key("REDIS_URL"));
        assert!(
            runtime
                .log()
                .iter()
                .all(|entry| !entry.starts_with("start:"))
        );
    }

    #[tokio::test]
    async fn docker_mode_fails_closed_without_docker() {
        let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:6379")]);
        let runtime = FakeRuntime::new(false, dead_endpoint());
        let dir = TempDir::new().expect("temp dir");
        let mut infra = make_infra(plan, InfraMode::Docker, runtime, false, &dir);

        let error = infra.provision().await.expect_err("docker is required");
        assert!(matches!(
            error,
            InfraError::DockerUnavailable {
                service: ServiceKind::Sqlite
            }
        ));
        assert!(!dir.path().join("state.json").exists());
    }

    #[tokio::test]
    async fn docker_mode_with_only_sqlite_does_not_require_docker() {
        let runtime = FakeRuntime::new(false, dead_endpoint());
        let dir = TempDir::new().expect("temp dir");
        let mut infra = make_infra(
            plan_from(&[]),
            InfraMode::Docker,
            runtime.clone(),
            false,
            &dir,
        );

        let outcome = infra.provision().await.expect("sqlite needs no docker");
        assert_eq!(outcome.services[0].kind, ServiceKind::Sqlite);
        assert_eq!(outcome.services[0].source, ServiceSource::Fallback);
        assert!(runtime.log().is_empty());
    }

    #[tokio::test]
    async fn fake_runtime_provision_then_shutdown_ordering() {
        let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:6379")]);
        let endpoint = dead_endpoint();
        let runtime = FakeRuntime::new(true, endpoint);
        let dir = TempDir::new().expect("temp dir");
        let mut infra = make_infra(
            plan.clone(),
            InfraMode::Docker,
            runtime.clone(),
            false,
            &dir,
        );

        infra.provision().await.expect("provision");
        infra.shutdown().await.expect("shutdown");
        assert_eq!(
            runtime.log(),
            vec![
                "available".to_string(),
                "start:redis".to_string(),
                "stop_all".to_string()
            ]
        );
        assert!(!dir.path().join("state.json").exists());

        let kept_runtime = FakeRuntime::new(true, dead_endpoint());
        let mut kept = make_infra(plan, InfraMode::Docker, kept_runtime.clone(), true, &dir);
        kept.provision().await.expect("provision");
        kept.shutdown().await.expect("shutdown");
        assert_eq!(
            kept_runtime.log(),
            vec![
                "available".to_string(),
                "start:redis".to_string(),
                "keep_all".to_string()
            ]
        );
        assert!(dir.path().join("state.json").exists());
    }

    #[tokio::test]
    async fn infra_none_never_probes_or_starts() {
        let plan = plan_from(&[
            ("DATABASE_URL", "postgres://localhost/app"),
            ("REDIS_URL", "redis://127.0.0.1:6379"),
        ]);
        let runtime = FakeRuntime::new(true, dead_endpoint());
        let dir = TempDir::new().expect("temp dir");
        let mut infra = make_infra(plan, InfraMode::None, runtime.clone(), false, &dir);

        let outcome = infra.provision().await.expect("provision");
        assert!(outcome.env.is_empty());
        assert!(
            outcome
                .services
                .iter()
                .all(|service| service.source == ServiceSource::Skipped)
        );
        assert!(runtime.log().is_empty());
    }

    #[tokio::test]
    async fn kept_container_endpoint_is_reused_and_adopted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let endpoint = Endpoint {
            host: addr.ip().to_string(),
            port: addr.port(),
        };
        let dir = TempDir::new().expect("temp dir");
        let state = InfraState {
            version: 1,
            namespace: "test-namespace".to_string(),
            mode: InfraMode::Auto,
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            services: vec![ProvisionedService {
                kind: ServiceKind::Redis,
                env_var: "REDIS_URL".to_string(),
                source: ServiceSource::Started,
                endpoint: Some(endpoint.to_string()),
                container_id: Some("kept-container".to_string()),
            }],
        };
        write_state(&dir.path().join("state.json"), &state).expect("state");

        let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:1")]);
        let runtime = FakeRuntime::new(false, dead_endpoint());
        let mut infra = make_infra(plan, InfraMode::Auto, runtime.clone(), false, &dir);

        let outcome = infra.provision().await.expect("provision");
        let redis = outcome
            .services
            .iter()
            .find(|service| service.kind == ServiceKind::Redis)
            .expect("redis");
        assert_eq!(redis.source, ServiceSource::Reused);
        assert_eq!(
            outcome.env.get("REDIS_URL"),
            Some(&format!("redis://{endpoint}"))
        );
        assert!(runtime.log().contains(&"adopt:kept-container".to_string()));
    }

    #[tokio::test]
    async fn auto_without_docker_falls_back_loudly() {
        let plan = plan_from(&[("DATABASE_URL", "postgres://127.0.0.1:1/app")]);
        let runtime = FakeRuntime::new(false, dead_endpoint());
        let dir = TempDir::new().expect("temp dir");
        let mut infra = make_infra(plan, InfraMode::Auto, runtime, false, &dir);

        let outcome = infra.provision().await.expect("provision");
        let database = outcome
            .services
            .iter()
            .find(|service| service.kind == ServiceKind::Postgres)
            .expect("database");
        assert_eq!(database.source, ServiceSource::Fallback);
        assert!(
            outcome
                .env
                .get("DATABASE_URL")
                .is_some_and(|url| url.starts_with("sqlite://"))
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("falling back to SQLite"))
        );
    }

    fn state_with(namespace: &str, updated_at: &str, container_id: Option<&str>) -> InfraState {
        InfraState {
            version: 1,
            namespace: namespace.to_string(),
            mode: InfraMode::Auto,
            updated_at: updated_at.to_string(),
            services: container_id
                .map(|container_id| {
                    vec![ProvisionedService {
                        kind: ServiceKind::Redis,
                        env_var: "REDIS_URL".to_string(),
                        source: ServiceSource::Started,
                        endpoint: Some("127.0.0.1:6379".to_string()),
                        container_id: Some(container_id.to_string()),
                    }]
                })
                .unwrap_or_default(),
        }
    }

    #[test]
    fn duration_parsing_accepts_suffixes_and_plain_seconds() {
        assert_eq!(parse_duration("7d"), Ok(DEFAULT_STALE_AFTER));
        assert_eq!(parse_duration("24h"), Ok(Duration::from_secs(86_400)));
        assert_eq!(parse_duration("90m"), Ok(Duration::from_secs(5_400)));
        assert_eq!(parse_duration("45"), Ok(Duration::from_secs(45)));
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration(" 2D "), Ok(Duration::from_secs(2 * 86_400)));
        assert_eq!(parse_duration("0"), Ok(Duration::ZERO));
    }

    #[test]
    fn duration_parsing_rejects_invalid_input() {
        for value in ["", "d", "-5", "1.5h", "7w", "abc", "99999999999999999999d"] {
            assert!(
                parse_duration(value).is_err(),
                "expected '{value}' to be rejected"
            );
        }
    }

    #[test]
    fn gc_policy_respects_infra_none_and_keep() {
        assert!(should_gc(InfraMode::Auto, false));
        assert!(should_gc(InfraMode::Docker, false));
        assert!(!should_gc(InfraMode::None, false));
        assert!(!should_gc(InfraMode::Auto, true));
        assert!(!should_gc(InfraMode::None, true));
    }

    #[tokio::test]
    async fn gc_removes_only_stale_namespaces_and_keeps_active_and_fresh() {
        use chrono::TimeZone;

        let dir = TempDir::new().expect("temp dir");
        let state_dir = dir.path().join(STATE_DIR);
        fs::create_dir_all(&state_dir).expect("state dir");
        let now = Utc
            .with_ymd_and_hms(2026, 12, 4, 12, 0, 0)
            .single()
            .expect("valid instant");

        let day = 86_400;
        write_state(
            &state_dir.join("active.json"),
            &state_with(
                "active",
                &(now - chrono::Duration::days(30)).to_rfc3339(),
                None,
            ),
        )
        .expect("active state");
        write_state(
            &state_dir.join("fresh.json"),
            &state_with(
                "fresh",
                &(now - chrono::Duration::days(1)).to_rfc3339(),
                None,
            ),
        )
        .expect("fresh state");
        write_state(
            &state_dir.join("stale.json"),
            &state_with(
                "stale",
                &(now - chrono::Duration::days(8)).to_rfc3339(),
                Some("stale-container"),
            ),
        )
        .expect("stale state");
        fs::write(state_dir.join("stale.sqlite"), b"local db").expect("stale sqlite");
        fs::write(state_dir.join("corrupt.json"), b"{ not json").expect("corrupt state");

        let runtime = FakeRuntime::new(false, dead_endpoint());
        let report = gc_stale_namespaces(
            &state_dir,
            "active",
            Duration::from_secs(7 * day),
            runtime.clone(),
            now,
        )
        .await;

        assert_eq!(report.removed, vec!["stale".to_string()]);
        assert!(report.kept.contains(&KeptNamespace {
            namespace: "active".to_string(),
            reason: GcReason::Active,
        }));
        assert!(report.kept.contains(&KeptNamespace {
            namespace: "fresh".to_string(),
            reason: GcReason::Fresh,
        }));
        assert!(report.kept.contains(&KeptNamespace {
            namespace: "corrupt".to_string(),
            reason: GcReason::Corrupt,
        }));
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("corrupt dev state")),
            "corrupt state must be reported: {:?}",
            report.warnings
        );

        assert!(state_dir.join("active.json").exists());
        assert!(state_dir.join("fresh.json").exists());
        assert!(!state_dir.join("stale.json").exists());
        assert!(!state_dir.join("stale.sqlite").exists());
        assert!(state_dir.join("corrupt.json").exists());
        assert_eq!(
            runtime.log(),
            vec!["adopt:stale-container".to_string(), "stop_all".to_string()]
        );
    }

    #[tokio::test]
    async fn gc_falls_back_to_file_mtime_when_timestamp_is_invalid() {
        use chrono::TimeZone;

        let dir = TempDir::new().expect("temp dir");
        let state_dir = dir.path().join(STATE_DIR);
        fs::create_dir_all(&state_dir).expect("state dir");
        let path = state_dir.join("old.json");
        write_state(&path, &state_with("old", "not-a-timestamp", None)).expect("state");

        let now = Utc
            .with_ymd_and_hms(2026, 12, 4, 12, 0, 0)
            .single()
            .expect("valid instant");
        let mtime = SystemTime::UNIX_EPOCH
            + Duration::from_secs(u64::try_from(now.timestamp()).expect("positive") - 10 * 86_400);
        fs::File::options()
            .write(true)
            .open(&path)
            .expect("open state")
            .set_times(fs::FileTimes::new().set_modified(mtime))
            .expect("set mtime");

        let report = gc_stale_namespaces(
            &state_dir,
            "active",
            Duration::from_secs(7 * 86_400),
            FakeRuntime::new(false, dead_endpoint()),
            now,
        )
        .await;

        assert_eq!(report.removed, vec!["old".to_string()]);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn gc_keeps_state_when_teardown_fails() {
        let dir = TempDir::new().expect("temp dir");
        let state_dir = dir.path().join(STATE_DIR);
        fs::create_dir_all(&state_dir).expect("state dir");
        let path = state_dir.join("stale.json");
        write_state(
            &path,
            &state_with(
                "stale",
                &(Utc::now() - chrono::Duration::days(30)).to_rfc3339(),
                Some("stuck-container"),
            ),
        )
        .expect("state");

        let runtime = FakeRuntime::failing_stop(false, dead_endpoint());
        let report = gc_stale_namespaces(
            &state_dir,
            "active",
            DEFAULT_STALE_AFTER,
            runtime,
            Utc::now(),
        )
        .await;

        assert!(report.removed.is_empty());
        assert!(report.kept.contains(&KeptNamespace {
            namespace: "stale".to_string(),
            reason: GcReason::TeardownFailed,
        }));
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("failed to stop containers"))
        );
        assert!(path.exists(), "state must survive a failed teardown");
    }

    #[tokio::test]
    async fn fresh_tears_down_previous_namespace_then_provisions() {
        let dir = TempDir::new().expect("temp dir");
        let state_path = dir.path().join("state.json");
        write_state(
            &state_path,
            &state_with(
                "test-namespace",
                "2026-01-01T00:00:00Z",
                Some("old-container"),
            ),
        )
        .expect("old state");
        let sqlite = dir.path().join("fallback.sqlite");
        fs::write(&sqlite, b"old db").expect("old sqlite");

        let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:6379")]);
        let runtime = FakeRuntime::new(true, dead_endpoint());
        let mut infra =
            make_infra(plan, InfraMode::Docker, runtime.clone(), false, &dir).with_fresh(true);

        let outcome = infra.provision().await.expect("fresh provision");
        assert!(
            outcome
                .services
                .iter()
                .any(|service| service.kind == ServiceKind::Redis
                    && service.source == ServiceSource::Started)
        );
        assert_eq!(
            runtime.log(),
            vec![
                "adopt:old-container".to_string(),
                "stop_all".to_string(),
                "available".to_string(),
                "start:redis".to_string(),
            ]
        );
        assert!(!sqlite.exists(), "fresh must drop the local database");
        let state = InfraState::load(&state_path).expect("new state");
        assert_eq!(state.namespace, "test-namespace");
    }

    #[tokio::test]
    async fn fresh_fails_closed_when_teardown_fails() {
        let dir = TempDir::new().expect("temp dir");
        let state_path = dir.path().join("state.json");
        write_state(
            &state_path,
            &state_with(
                "test-namespace",
                "2026-01-01T00:00:00Z",
                Some("stuck-container"),
            ),
        )
        .expect("old state");
        let sqlite = dir.path().join("fallback.sqlite");
        fs::write(&sqlite, b"old db").expect("old sqlite");

        let plan = plan_from(&[("REDIS_URL", "redis://127.0.0.1:6379")]);
        let runtime = FakeRuntime::failing_stop(true, dead_endpoint());
        let mut infra =
            make_infra(plan, InfraMode::Docker, runtime.clone(), false, &dir).with_fresh(true);

        let error = infra.provision().await.expect_err("teardown must fail");
        assert!(matches!(error, InfraError::TeardownFailed { .. }));
        assert_eq!(
            runtime.log(),
            vec!["adopt:stuck-container".to_string(), "stop_all".to_string()]
        );
        assert!(state_path.exists(), "state must survive a failed teardown");
        assert!(sqlite.exists(), "database must survive a failed teardown");
    }

    #[tokio::test]
    async fn shutdown_surfaces_teardown_failure_and_keeps_state() {
        let dir = TempDir::new().expect("temp dir");
        let state_path = dir.path().join("state.json");
        write_state(
            &state_path,
            &state_with(
                "test-namespace",
                "2026-01-01T00:00:00Z",
                Some("stuck-container"),
            ),
        )
        .expect("state");

        let runtime = FakeRuntime::failing_stop(false, dead_endpoint());
        let mut infra = make_infra(plan_from(&[]), InfraMode::Auto, runtime, false, &dir);
        let error = infra.shutdown().await.expect_err("teardown must fail");
        assert!(matches!(error, InfraError::TeardownFailed { .. }));
        assert!(state_path.exists());

        let kept_runtime = FakeRuntime::failing_stop(false, dead_endpoint());
        let mut kept = make_infra(
            plan_from(&[]),
            InfraMode::Auto,
            kept_runtime.clone(),
            true,
            &dir,
        );
        kept.shutdown().await.expect("--keep never tears down");
        assert_eq!(kept_runtime.log(), vec!["keep_all".to_string()]);
        assert!(state_path.exists());
    }
}
