use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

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
    #[cfg(feature = "dev-infra")]
    pub(super) fn container_port(self) -> Option<u16> {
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
