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

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};

mod namespace;
mod plan;
mod provision;
mod runtime;
mod state;
#[cfg(test)]
mod tests;

pub use self::namespace::{detect_branch, namespace_for};
pub use self::plan::InfraPlan;
pub use self::provision::{DevInfra, InfraOutcome, PlannedInfra};
pub use self::runtime::DockerRuntime;
pub use self::state::{GcReport, gc_stale_namespaces, should_gc};

#[cfg(test)]
pub use self::plan::{Endpoint, InfraService, ServiceKind, probe_endpoint, url_for_endpoint};
#[cfg(test)]
pub use self::provision::{InfraError, ProvisionedService, ServiceSource};
#[cfg(test)]
pub use self::runtime::{ContainerRuntime, StartedService};
#[cfg(test)]
pub use self::state::{GcReason, InfraState, KeptNamespace, write_state};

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
