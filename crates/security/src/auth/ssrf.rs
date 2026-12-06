//! Shared SSRF protection and hardened `reqwest::Client` construction for auth HTTP clients.

use std::sync::Arc;
use std::time::Duration;

use rume_foundation::ssrf::{SsrfSafeDnsResolver, validate_host};
use url::Url;

use crate::auth::error::AuthError;

pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Ports allowed for outbound auth URLs when HTTPS is required.
pub(crate) const DEFAULT_ALLOWED_AUTH_PORTS: &[u16] = &[443];

pub(crate) fn validate_outbound_url(
    parsed: &Url,
    allow_http: bool,
    label: &str,
) -> Result<(), AuthError> {
    validate_outbound_url_with_ports(parsed, allow_http, label, DEFAULT_ALLOWED_AUTH_PORTS)
}

pub(crate) fn validate_outbound_url_with_ports(
    parsed: &Url,
    allow_http: bool,
    label: &str,
    allowed_ports: &[u16],
) -> Result<(), AuthError> {
    if allow_http {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(AuthError::InvalidCredentials(format!(
                "{label} must use http or https"
            )));
        }
    } else if parsed.scheme() != "https" {
        return Err(AuthError::InvalidCredentials(format!(
            "{label} must use HTTPS"
        )));
    }

    if parsed.username() != "" || parsed.password().is_some() {
        return Err(AuthError::InvalidCredentials(format!(
            "{label} must not contain userinfo"
        )));
    }

    let Some(host) = parsed.host_str() else {
        return Err(AuthError::InvalidCredentials(format!(
            "{label} missing host"
        )));
    };

    if !allow_http {
        validate_host(host).map_err(|reason| {
            AuthError::InvalidCredentials(format!("{label} blocked by SSRF protection: {reason}"))
        })?;

        let port = parsed.port_or_known_default().unwrap_or(443);
        if !allowed_ports.contains(&port) {
            return Err(AuthError::InvalidCredentials(format!(
                "{label} port {port} is not an allowed outbound auth port"
            )));
        }
    }

    Ok(())
}

/// `reqwest` glue around the shared [`SsrfSafeDnsResolver`].
///
/// Why: the resolver logic lives once in `rume-foundation::ssrf`; this local
/// newtype exists only because `reqwest::dns::Resolve` is a foreign trait and
/// the orphan rule requires a type local to this crate.
#[derive(Debug)]
struct ReqwestSsrfResolver;

impl reqwest::dns::Resolve for ReqwestSsrfResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = SsrfSafeDnsResolver
                .resolve(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub(crate) fn build_hardened_client(
    timeout: Duration,
    allow_http: bool,
) -> Result<reqwest::Client, AuthError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .timeout(timeout);
    if !allow_http {
        builder = builder.dns_resolver(Arc::new(ReqwestSsrfResolver));
    }
    builder
        .build()
        .map_err(|e| AuthError::ProviderError(format!("HTTP client error: {e}")))
}
