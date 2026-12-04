use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::InfraMode;
use super::provision::{InfraError, ProvisionedService};
use super::runtime::ContainerRuntime;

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
pub(super) fn remove_if_exists(path: &Path) -> Result<(), InfraError> {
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
