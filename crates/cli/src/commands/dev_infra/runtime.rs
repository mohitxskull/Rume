#[cfg(feature = "dev-infra")]
use testcontainers_modules::testcontainers::core::client::docker_client_instance;
#[cfg(feature = "dev-infra")]
use testcontainers_modules::testcontainers::runners::AsyncRunner;
#[cfg(feature = "dev-infra")]
use testcontainers_modules::testcontainers::{ContainerAsync, Image, ImageExt};
#[cfg(feature = "dev-infra")]
use testcontainers_modules::{
    mysql::Mysql, nats::Nats, postgres::Postgres, rabbitmq::RabbitMq, redis::Redis,
};

use super::BoxFuture;
use super::plan::{Endpoint, InfraService};
#[cfg(feature = "dev-infra")]
use super::plan::{ServiceKind, url_for_endpoint};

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

#[cfg(feature = "dev-infra")]
enum ContainerHandle {
    Postgres(ContainerAsync<Postgres>),
    Mysql(ContainerAsync<Mysql>),
    Redis(ContainerAsync<Redis>),
    Nats(ContainerAsync<Nats>),
    RabbitMq(ContainerAsync<RabbitMq>),
}

#[cfg(feature = "dev-infra")]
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

#[cfg(feature = "dev-infra")]
/// Real Docker-backed runtime using the workspace `testcontainers-modules` dependency.
#[derive(Default)]
#[cfg(feature = "dev-infra")]
pub struct DockerRuntime {
    handles: Vec<ContainerHandle>,
    adopted: Vec<String>,
    available: Option<bool>,
}

#[cfg(feature = "dev-infra")]
impl DockerRuntime {
    /// Creates an empty runtime.
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(feature = "dev-infra")]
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

#[cfg(feature = "dev-infra")]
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

/// Stub runtime when the CLI is built without the `dev-infra` feature.
#[cfg(not(feature = "dev-infra"))]
#[derive(Default)]
pub struct DockerRuntime;

#[cfg(not(feature = "dev-infra"))]
impl DockerRuntime {
    /// Creates an empty runtime.
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(feature = "dev-infra"))]
impl ContainerRuntime for DockerRuntime {
    fn available(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async { false })
    }

    fn start(
        &mut self,
        service: &InfraService,
        _namespace: &str,
    ) -> BoxFuture<'_, Result<StartedService, String>> {
        let kind = service.kind;
        Box::pin(async move {
            Err(format!(
                "cannot start {}: this rume binary was built without the `dev-infra` feature; \
                 rebuild with `--features dev-infra` or download a prebuilt binary",
                kind.as_str()
            ))
        })
    }

    fn adopt(&mut self, _container_id: String) {}

    fn stop_all(&mut self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn keep_all(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
