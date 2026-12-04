//! Typed, config-driven service transport selection.
//!
//! Applications describe a service in TOML:
//!
//! ```toml
//! [services.orders]
//! transport = "http"                 # inproc | http | grpc
//! base_url = "http://orders:8080"
//! service_identity = "billing-service"
//! api_version = "v1"
//! tenant_required = true
//! timeout_ms = 2000
//! max_attempts = 3
//! ```
//!
//! [`ServiceConfig::from_toml`] parses and validates it, and
//! [`ServiceRegistry::register_from_config`] selects the matching branch of a
//! caller-provided [`ServiceFactory`]. Unknown keys, missing required fields,
//! and transport-irrelevant keys are rejected rather than ignored.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rume_http::client::service::{ServiceClientConfig, TenantRequirement};

use super::{ServiceError, ServiceRegistry};

/// gRPC transport settings for one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcServiceConfig {
    /// Target endpoint, e.g. `http://orders:50051`.
    pub endpoint: String,
    /// Identity asserted on every call.
    pub service_identity: String,
    /// Contract version sent in `x-api-version`.
    pub api_version: String,
    /// Whether a tenant header is mandatory.
    pub tenant_required: bool,
    /// Overall call timeout.
    pub timeout: Duration,
    /// Maximum attempts including the first.
    pub max_attempts: u32,
}

/// Selected transport for a service.
#[derive(Debug, Clone)]
pub enum ServiceTransport {
    /// Direct in-process dispatch.
    InProcess,
    /// HTTP transport over `ServiceHttpClient`.
    Http(ServiceClientConfig),
    /// gRPC transport settings.
    Grpc(GrpcServiceConfig),
}

/// One parsed service section.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// Service name (the TOML key).
    pub name: String,
    /// Selected transport and its settings.
    pub transport: ServiceTransport,
}

impl ServiceConfig {
    /// Parses `[services.<name>]` from a TOML value.
    pub fn from_toml(
        name: impl Into<String>,
        value: &toml::Value,
    ) -> Result<Self, ServiceConfigError> {
        let name = name.into();
        if name.trim().is_empty() {
            return Err(ServiceConfigError::EmptyName);
        }

        let table = value.as_table().ok_or(ServiceConfigError::NotATable)?;
        let transport_name = table
            .get("transport")
            .and_then(toml::Value::as_str)
            .ok_or(ServiceConfigError::MissingField { field: "transport" })?;

        let (kind, allowed): (&str, &[&str]) = match transport_name {
            "inproc" | "in-process" => ("inproc", &["transport"]),
            "http" => (
                "http",
                &[
                    "transport",
                    "base_url",
                    "service_identity",
                    "api_version",
                    "expected_tenant",
                    "tenant_required",
                    "timeout_ms",
                    "connect_timeout_ms",
                    "max_attempts",
                    "initial_backoff_ms",
                    "max_backoff_ms",
                    "retry_non_idempotent",
                ],
            ),
            "grpc" => (
                "grpc",
                &[
                    "transport",
                    "endpoint",
                    "service_identity",
                    "api_version",
                    "tenant_required",
                    "timeout_ms",
                    "max_attempts",
                ],
            ),
            other => {
                return Err(ServiceConfigError::InvalidTransport {
                    transport: other.to_string(),
                });
            }
        };

        for key in table.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(ServiceConfigError::IrrelevantKey {
                    transport: kind,
                    key: key.clone(),
                });
            }
        }

        let transport = match kind {
            "inproc" => ServiceTransport::InProcess,
            "http" => {
                let base_url = required_string(table, "base_url")?;
                let service_identity = required_string(table, "service_identity")?;
                let tenant_required = optional_bool(table, "tenant_required")?.unwrap_or(false);

                let mut config = ServiceClientConfig::try_new(base_url, service_identity)
                    .map_err(|err| ServiceConfigError::InvalidValue {
                        key: "base_url".to_string(),
                        message: err.to_string(),
                    })?
                    .with_api_version(
                        optional_string(table, "api_version")?.unwrap_or_else(|| "v1".to_string()),
                    )
                    .map_err(|err| invalid_config("api_version", err))?
                    .with_tenant_requirement(if tenant_required {
                        TenantRequirement::Required
                    } else {
                        TenantRequirement::Optional
                    })
                    .with_timeout(
                        optional_millis(table, "timeout_ms")?.unwrap_or(Duration::from_secs(5)),
                    )
                    .map_err(|err| invalid_config("timeout_ms", err))?
                    .with_connect_timeout(
                        optional_millis(table, "connect_timeout_ms")?
                            .unwrap_or(Duration::from_secs(2)),
                    )
                    .map_err(|err| invalid_config("connect_timeout_ms", err))?
                    .with_retry(rume_http::client::RetryConfig {
                        max_attempts: optional_attempts(table)?.unwrap_or(1),
                        initial_backoff: optional_millis(table, "initial_backoff_ms")?
                            .unwrap_or(Duration::from_millis(50)),
                        max_backoff: optional_millis(table, "max_backoff_ms")?
                            .unwrap_or(Duration::from_secs(5)),
                        retry_non_idempotent: optional_bool(table, "retry_non_idempotent")?
                            .unwrap_or(false),
                    })
                    .map_err(|err| invalid_config("retry", err))?;
                if let Some(expected_tenant) = optional_string(table, "expected_tenant")? {
                    config = config
                        .with_expected_tenant(expected_tenant)
                        .map_err(|err| invalid_config("expected_tenant", err))?;
                }
                ServiceTransport::Http(config)
            }
            "grpc" => ServiceTransport::Grpc(GrpcServiceConfig {
                endpoint: required_string(table, "endpoint")?,
                service_identity: required_string(table, "service_identity")?,
                api_version: optional_string(table, "api_version")?
                    .unwrap_or_else(|| "v1".to_string()),
                tenant_required: optional_bool(table, "tenant_required")?.unwrap_or(false),
                timeout: optional_millis(table, "timeout_ms")?.unwrap_or(Duration::from_secs(5)),
                max_attempts: optional_attempts(table)?.unwrap_or(1),
            }),
            _ => unreachable!("validated above"),
        };

        Ok(Self { name, transport })
    }

    /// Short transport name for diagnostics.
    pub fn transport_name(&self) -> &'static str {
        match self.transport {
            ServiceTransport::InProcess => "inproc",
            ServiceTransport::Http(_) => "http",
            ServiceTransport::Grpc(_) => "grpc",
        }
    }
}

fn required_string(
    table: &toml::map::Map<String, toml::Value>,
    key: &'static str,
) -> Result<String, ServiceConfigError> {
    let value = table
        .get(key)
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .ok_or(ServiceConfigError::MissingField { field: key })?;
    if value.trim().is_empty() {
        return Err(ServiceConfigError::InvalidValue {
            key: key.to_string(),
            message: "must not be empty".to_string(),
        });
    }
    Ok(value)
}

fn optional_string(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
) -> Result<Option<String>, ServiceConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(|value| Some(value.to_string()))
            .ok_or_else(|| ServiceConfigError::InvalidValue {
                key: key.to_string(),
                message: "must be a string".to_string(),
            }),
    }
}

fn optional_bool(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
) -> Result<Option<bool>, ServiceConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| ServiceConfigError::InvalidValue {
                key: key.to_string(),
                message: "must be a boolean".to_string(),
            }),
    }
}

fn optional_millis(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
) -> Result<Option<Duration>, ServiceConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_integer()
            .and_then(|value| u64::try_from(value).ok())
            .map(|value| Some(Duration::from_millis(value)))
            .ok_or_else(|| ServiceConfigError::InvalidValue {
                key: key.to_string(),
                message: "must be a non-negative integer of milliseconds".to_string(),
            }),
    }
}

fn optional_attempts(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Option<u32>, ServiceConfigError> {
    match table.get("max_attempts") {
        None => Ok(None),
        Some(value) => value
            .as_integer()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value >= 1)
            .map(Some)
            .ok_or_else(|| ServiceConfigError::InvalidValue {
                key: "max_attempts".to_string(),
                message: "must be an integer >= 1".to_string(),
            }),
    }
}

/// Invalid or unsupported service configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceConfigError {
    /// Service name is empty.
    EmptyName,
    /// The section is not a TOML table.
    NotATable,
    /// A required field is absent.
    MissingField {
        /// Field name.
        field: &'static str,
    },
    /// The transport name is not recognized.
    InvalidTransport {
        /// Offending value.
        transport: String,
    },
    /// A key is not valid for the selected transport.
    IrrelevantKey {
        /// Selected transport.
        transport: &'static str,
        /// Offending key.
        key: String,
    },
    /// A field has the wrong type or value.
    InvalidValue {
        /// Field name.
        key: String,
        /// Why it is invalid.
        message: String,
    },
}

impl fmt::Display for ServiceConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => f.write_str("service name must not be empty"),
            Self::NotATable => f.write_str("service config must be a TOML table"),
            Self::MissingField { field } => write!(f, "service config is missing `{field}`"),
            Self::InvalidTransport { transport } => write!(
                f,
                "unknown service transport '{transport}' (expected inproc, http, or grpc)"
            ),
            Self::IrrelevantKey { transport, key } => write!(
                f,
                "service config key `{key}` is not valid for the `{transport}` transport"
            ),
            Self::InvalidValue { key, message } => {
                write!(f, "service config `{key}` is invalid: {message}")
            }
        }
    }
}

impl std::error::Error for ServiceConfigError {}

/// Builds one transport-specific implementation of an API trait.
pub trait ServiceFactory<A>: Send + Sync + 'static
where
    A: ?Sized + Send + Sync + 'static,
{
    /// Builds the in-process implementation.
    fn in_process(&self) -> Result<Arc<A>, ServiceError>;

    /// Builds the HTTP implementation.
    fn http(&self, config: &ServiceClientConfig) -> Result<Arc<A>, ServiceError>;

    /// Builds the gRPC implementation.
    fn grpc(&self, config: &GrpcServiceConfig) -> Result<Arc<A>, ServiceError> {
        Err(ServiceError::UnsupportedTransport {
            service: std::any::type_name::<A>(),
            transport: "grpc",
            detail: Some(format!("endpoint {}", config.endpoint)),
        })
    }
}

impl ServiceRegistry {
    /// Builds and binds `A` according to `config` using `factory`.
    ///
    /// # Errors
    /// Returns the factory's error, or [`ServiceError::Duplicate`] when `A` is
    /// already bound.
    pub fn register_from_config<A, F>(
        &mut self,
        config: &ServiceConfig,
        factory: F,
    ) -> Result<(), ServiceError>
    where
        A: ?Sized + Send + Sync + 'static,
        F: ServiceFactory<A>,
    {
        let service = match &config.transport {
            ServiceTransport::InProcess => factory.in_process()?,
            ServiceTransport::Http(config) => factory.http(config)?,
            ServiceTransport::Grpc(config) => factory.grpc(config)?,
        };
        self.register::<A>(service)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::ServiceFuture;
    use rume_foundation::AppError;

    trait EchoApi: Send + Sync + 'static {
        fn echo(&self) -> ServiceFuture<'_, Result<String, AppError>>;
    }

    struct Echo(&'static str);

    impl EchoApi for Echo {
        fn echo(&self) -> ServiceFuture<'_, Result<String, AppError>> {
            Box::pin(async move { Ok(self.0.to_string()) })
        }
    }

    #[derive(Default)]
    struct RecordingFactory;

    impl ServiceFactory<dyn EchoApi> for RecordingFactory {
        fn in_process(&self) -> Result<Arc<dyn EchoApi>, ServiceError> {
            Ok(Arc::new(Echo("inproc")))
        }

        fn http(&self, config: &ServiceClientConfig) -> Result<Arc<dyn EchoApi>, ServiceError> {
            assert_eq!(config.base_url(), "http://echo:8080");
            Ok(Arc::new(Echo("http")))
        }

        fn grpc(&self, config: &GrpcServiceConfig) -> Result<Arc<dyn EchoApi>, ServiceError> {
            assert_eq!(config.endpoint, "http://echo:50051");
            Ok(Arc::new(Echo("grpc")))
        }
    }

    fn parse(section: &str) -> ServiceConfig {
        let value: toml::Value = toml::from_str(section).expect("toml");
        ServiceConfig::from_toml("echo", &value).expect("config")
    }

    #[test]
    fn parses_each_transport() {
        let inproc = parse("transport = \"inproc\"");
        assert_eq!(inproc.transport_name(), "inproc");

        let http = parse(
            r#"
transport = "http"
base_url = "http://echo:8080"
service_identity = "billing"
tenant_required = true
timeout_ms = 1500
max_attempts = 4
"#,
        );
        match http.transport {
            ServiceTransport::Http(config) => {
                assert_eq!(config.base_url(), "http://echo:8080");
                assert_eq!(config.service_identity(), "billing");
                assert_eq!(config.tenant_requirement(), TenantRequirement::Required);
                assert_eq!(config.timeout(), Duration::from_millis(1500));
                assert_eq!(config.retry().max_attempts, 4);
            }
            other => panic!("expected http, got {other:?}"),
        }

        let grpc = parse(
            r#"
transport = "grpc"
endpoint = "http://echo:50051"
service_identity = "billing"
max_attempts = 2
"#,
        );
        match grpc.transport {
            ServiceTransport::Grpc(config) => {
                assert_eq!(config.endpoint, "http://echo:50051");
                assert_eq!(config.service_identity, "billing");
                assert_eq!(config.max_attempts, 2);
            }
            other => panic!("expected grpc, got {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_configurations() {
        let value: toml::Value = toml::from_str("transport = \"carrier-pigeon\"").unwrap();
        assert!(matches!(
            ServiceConfig::from_toml("echo", &value),
            Err(ServiceConfigError::InvalidTransport { .. })
        ));

        let value: toml::Value =
            toml::from_str("transport = \"http\"\nservice_identity = \"a\"").unwrap();
        assert_eq!(
            ServiceConfig::from_toml("echo", &value).unwrap_err(),
            ServiceConfigError::MissingField { field: "base_url" }
        );

        let value: toml::Value =
            toml::from_str("transport = \"inproc\"\nbase_url = \"http://x\"").unwrap();
        assert!(matches!(
            ServiceConfig::from_toml("echo", &value),
            Err(ServiceConfigError::IrrelevantKey { .. })
        ));

        let value: toml::Value = toml::from_str(
            "transport = \"http\"\nbase_url = \"http://x\"\nservice_identity = \"a\"\ntimeout_ms = -1",
        )
        .unwrap();
        assert!(matches!(
            ServiceConfig::from_toml("echo", &value),
            Err(ServiceConfigError::InvalidValue { .. })
        ));

        let value: toml::Value = toml::from_str(
            "transport = \"http\"\nbase_url = \"http://x\"\nservice_identity = \"a\"\nmax_attempts = 0",
        )
        .unwrap();
        assert!(matches!(
            ServiceConfig::from_toml("echo", &value),
            Err(ServiceConfigError::InvalidValue { .. })
        ));

        let value: toml::Value = toml::from_str("transport = \"inproc\"\nextra = 1").unwrap();
        assert!(matches!(
            ServiceConfig::from_toml("echo", &value),
            Err(ServiceConfigError::IrrelevantKey { .. })
        ));
    }

    #[tokio::test]
    async fn registry_selects_the_configured_transport() {
        let mut registry = ServiceRegistry::new();
        registry
            .register_from_config::<dyn EchoApi, _>(
                &parse("transport = \"inproc\""),
                RecordingFactory,
            )
            .expect("inproc binding");
        assert_eq!(
            registry.get::<dyn EchoApi>().unwrap().echo().await.unwrap(),
            "inproc"
        );

        let mut registry = ServiceRegistry::new();
        registry
            .register_from_config::<dyn EchoApi, _>(
                &parse(
                    "transport = \"http\"\nbase_url = \"http://echo:8080\"\nservice_identity = \"billing\"",
                ),
                RecordingFactory,
            )
            .expect("http binding");
        assert_eq!(
            registry.get::<dyn EchoApi>().unwrap().echo().await.unwrap(),
            "http"
        );

        let mut registry = ServiceRegistry::new();
        registry
            .register_from_config::<dyn EchoApi, _>(
                &parse(
                    "transport = \"grpc\"\nendpoint = \"http://echo:50051\"\nservice_identity = \"billing\"",
                ),
                RecordingFactory,
            )
            .expect("grpc binding");
        assert_eq!(
            registry.get::<dyn EchoApi>().unwrap().echo().await.unwrap(),
            "grpc"
        );
    }

    #[test]
    fn registry_rejects_duplicate_bindings_from_config() {
        let mut registry = ServiceRegistry::new();
        registry
            .register_from_config::<dyn EchoApi, _>(
                &parse("transport = \"inproc\""),
                RecordingFactory,
            )
            .expect("first");
        let err = registry
            .register_from_config::<dyn EchoApi, _>(
                &parse("transport = \"inproc\""),
                RecordingFactory,
            )
            .expect_err("duplicate");
        assert!(matches!(err, ServiceError::Duplicate { .. }));
    }
}

fn invalid_config(key: &str, err: impl std::fmt::Display) -> ServiceConfigError {
    ServiceConfigError::InvalidValue {
        key: key.to_string(),
        message: err.to_string(),
    }
}
