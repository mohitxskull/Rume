use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::namespace::{sqlite_path, state_path};
use super::plan::{
    Endpoint, InfraPlan, InfraService, ServiceKind, probe_endpoint, url_for_endpoint,
};
use super::runtime::{ContainerRuntime, DockerRuntime};
use super::state::{InfraState, remove_if_exists, write_state};
use super::{BoxFuture, DEFAULT_PROBE_TIMEOUT, InfraMode};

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
