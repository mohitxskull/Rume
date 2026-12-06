//! Typed service-to-service HTTP transport over [`RumeClient`].
//!
//! [`ServiceHttpClient`] is the HTTP half of Rume's location-transparent module
//! calls. A consuming API trait implementation delegates to this client, so the
//! call site never depends on the transport.
//!
//! Every call propagates the W3C `traceparent`/`tracestate`, `x-request-id`,
//! `x-tenant-id`, `x-service-identity`, and `x-api-version` headers. Tenant
//! requirements are validated *before* the request is sent: a call with a
//! missing or mismatched tenant fails closed instead of leaking across tenants.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use reqwest::{Method, Url};
use rume_foundation::error::AppError;
use rume_foundation::telemetry::{X_REQUEST_ID, is_valid_request_id};
use rume_observability::trace_context::{TRACEPARENT, TRACESTATE, TraceContext};
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::client::{OutboundHttpError, RetryConfig, RumeClient};
use crate::resilience::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig};

/// Tenant header forwarded on service calls.
pub const X_TENANT_ID: &str = "x-tenant-id";
/// Service identity header (mTLS identity or short-lived service token subject).
pub const X_SERVICE_IDENTITY: &str = "x-service-identity";
/// Contract/API version header.
pub const X_API_VERSION: &str = "x-api-version";
/// Optional delegated-user claim for service calls made on behalf of a user.
pub const X_ON_BEHALF_OF: &str = "x-on-behalf-of";

/// Default API version header value.
pub const DEFAULT_API_VERSION: &str = "v1";

/// Whether a tenant ID must accompany every call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TenantRequirement {
    /// Forward the tenant when present.
    #[default]
    Optional,
    /// Reject calls without a tenant ID.
    Required,
}

/// Typed configuration for [`ServiceHttpClient`].
///
/// `base_url` and `service_identity` are required; everything else has a
/// production-safe default.
#[derive(Debug, Clone)]
pub struct ServiceClientConfig {
    base_url: String,
    service_identity: String,
    api_version: String,
    expected_tenant: Option<String>,
    tenant_requirement: TenantRequirement,
    timeout: Duration,
    connect_timeout: Duration,
    retry: RetryConfig,
    circuit_breaker: Option<CircuitBreakerConfig>,
    allow_private_networks: bool,
}

impl ServiceClientConfig {
    /// Creates a validated config for `base_url` with `service_identity` and
    /// production-safe defaults.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::Config`] when `base_url` is not an
    /// absolute `http(s)` URL with a host, or `service_identity` is empty or
    /// not a valid header value.
    pub fn try_new(
        base_url: impl AsRef<str>,
        service_identity: impl Into<String>,
    ) -> Result<Self, ServiceClientError> {
        let base_url = base_url.as_ref().trim().trim_end_matches('/').to_string();
        let parsed = Url::parse(&base_url).map_err(|err| {
            ServiceClientError::Config(format!("invalid base URL '{base_url}': {err}"))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(ServiceClientError::Config(format!(
                "base URL '{base_url}' must be an absolute http(s) URL with a host"
            )));
        }
        let service_identity = service_identity.into();
        validate_header_value("service identity", &service_identity)
            .map_err(|err| ServiceClientError::Config(err.to_string()))?;
        Ok(Self {
            base_url,
            service_identity,
            api_version: DEFAULT_API_VERSION.to_string(),
            expected_tenant: None,
            tenant_requirement: TenantRequirement::Optional,
            timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
            retry: RetryConfig {
                max_attempts: 1,
                ..RetryConfig::default()
            },
            circuit_breaker: None,
            allow_private_networks: false,
        })
    }

    /// Base URL of the target service.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Identity asserted on every call.
    pub fn service_identity(&self) -> &str {
        &self.service_identity
    }

    /// Contract/API version sent in `x-api-version`.
    pub fn api_version(&self) -> &str {
        &self.api_version
    }

    /// Tenant the target service must match, if pinned.
    pub fn expected_tenant(&self) -> Option<&str> {
        self.expected_tenant.as_deref()
    }

    /// Whether a tenant ID is mandatory.
    pub fn tenant_requirement(&self) -> TenantRequirement {
        self.tenant_requirement
    }

    /// Overall timeout across all retry attempts.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// TCP/TLS connect timeout.
    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Retry policy.
    pub fn retry(&self) -> &RetryConfig {
        &self.retry
    }

    /// Optional per-target circuit breaker settings.
    pub fn circuit_breaker(&self) -> Option<&CircuitBreakerConfig> {
        self.circuit_breaker.as_ref()
    }

    /// Sets the contract/API version.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::Config`] when the value is empty or not
    /// safe as an HTTP header value.
    pub fn with_api_version(
        mut self,
        api_version: impl Into<String>,
    ) -> Result<Self, ServiceClientError> {
        let api_version = api_version.into();
        validate_header_value("api version", &api_version)
            .map_err(|err| ServiceClientError::Config(err.to_string()))?;
        self.api_version = api_version;
        Ok(self)
    }

    /// Pins the tenant the target service must match.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::InvalidTenant`] when the tenant is malformed.
    pub fn with_expected_tenant(
        mut self,
        tenant: impl Into<String>,
    ) -> Result<Self, ServiceClientError> {
        let tenant = tenant.into();
        validate_tenant(&tenant)?;
        self.expected_tenant = Some(tenant);
        Ok(self)
    }

    /// Sets whether a tenant ID is mandatory.
    pub fn with_tenant_requirement(mut self, requirement: TenantRequirement) -> Self {
        self.tenant_requirement = requirement;
        self
    }

    /// Sets the overall timeout.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::Config`] when the timeout is zero.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, ServiceClientError> {
        if timeout.is_zero() {
            return Err(ServiceClientError::Config(
                "timeout must be greater than zero".to_string(),
            ));
        }
        self.timeout = timeout;
        Ok(self)
    }

    /// Sets the connect timeout.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::Config`] when the timeout is zero.
    pub fn with_connect_timeout(
        mut self,
        connect_timeout: Duration,
    ) -> Result<Self, ServiceClientError> {
        if connect_timeout.is_zero() {
            return Err(ServiceClientError::Config(
                "connect timeout must be greater than zero".to_string(),
            ));
        }
        self.connect_timeout = connect_timeout;
        Ok(self)
    }

    /// Sets the retry policy.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::Config`] when `max_attempts` is zero.
    pub fn with_retry(mut self, retry: RetryConfig) -> Result<Self, ServiceClientError> {
        if retry.max_attempts == 0 {
            return Err(ServiceClientError::Config(
                "retry max_attempts must be at least 1".to_string(),
            ));
        }
        self.retry = retry;
        Ok(self)
    }

    /// Sets the circuit breaker configuration.
    pub fn with_circuit_breaker(mut self, circuit_breaker: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Some(circuit_breaker);
        self
    }

    /// Allows calls to private, loopback, and link-local targets (internal meshes, tests).
    pub fn with_private_networks(mut self) -> Self {
        self.allow_private_networks = true;
        self
    }

    /// Whether private-network targets are allowed.
    pub fn allows_private_networks(&self) -> bool {
        self.allow_private_networks
    }
}

/// Per-call context propagated to the target service.
#[derive(Debug, Clone, Default)]
pub struct ServiceCallContext {
    /// Request correlation ID (`x-request-id`). A valid ID is required when set.
    pub request_id: Option<String>,
    /// W3C trace context. When absent, `RumeClient` injects the current span context.
    pub trace_context: Option<TraceContext>,
    /// Tenant ID (`x-tenant-id`).
    pub tenant_id: Option<String>,
    /// Delegated-user subject (`x-on-behalf-of`).
    pub on_behalf_of: Option<String>,
}

impl ServiceCallContext {
    /// Creates an empty call context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Captures the currently active W3C trace context, if any.
    pub fn from_current_trace() -> Self {
        Self {
            trace_context: TraceContext::current(),
            ..Self::default()
        }
    }

    /// Sets the request correlation ID.
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    /// Sets an explicit W3C trace context.
    pub fn with_trace_context(mut self, trace_context: TraceContext) -> Self {
        self.trace_context = Some(trace_context);
        self
    }

    /// Sets the tenant ID.
    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Sets the delegated-user subject.
    pub fn with_on_behalf_of(mut self, subject: impl Into<String>) -> Self {
        self.on_behalf_of = Some(subject.into());
        self
    }

    /// Validates this context against `config` without performing I/O.
    ///
    /// # Errors
    /// Fails closed when a required tenant is missing, an expected tenant does
    /// not match, or a propagated value is malformed.
    pub fn validate(&self, config: &ServiceClientConfig) -> Result<(), ServiceClientError> {
        if let Some(request_id) = &self.request_id
            && !is_valid_request_id(request_id)
        {
            return Err(ServiceClientError::InvalidRequestId(request_id.clone()));
        }
        if let Some(trace) = &self.trace_context
            && !TraceContext::is_valid_traceparent(&trace.traceparent)
        {
            return Err(ServiceClientError::Config(
                "invalid W3C traceparent in call context".to_string(),
            ));
        }
        if let Some(tenant) = &self.tenant_id {
            validate_tenant(tenant)?;
        }
        if let Some(subject) = &self.on_behalf_of {
            validate_header_value("on-behalf-of", subject)?;
        }
        if config.tenant_requirement == TenantRequirement::Required && self.tenant_id.is_none() {
            return Err(ServiceClientError::MissingTenant);
        }
        if let Some(expected) = &config.expected_tenant {
            match &self.tenant_id {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(ServiceClientError::TenantMismatch {
                        expected: expected.clone(),
                        actual: actual.clone(),
                    });
                }
                None => {
                    return Err(ServiceClientError::TenantMismatch {
                        expected: expected.clone(),
                        actual: "<missing>".to_string(),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Errors returned by [`ServiceHttpClient`].
#[derive(Debug, Error)]
pub enum ServiceClientError {
    /// Invalid client configuration or call parameters.
    #[error("invalid service client config: {0}")]
    Config(String),
    /// Underlying transport, timeout, or circuit-breaker failure.
    #[error(transparent)]
    Transport(#[from] OutboundHttpError),
    /// A tenant ID was required but not provided.
    #[error("service call requires a tenant ID")]
    MissingTenant,
    /// The call tenant does not match the configured target tenant.
    #[error("tenant mismatch: expected '{expected}', got '{actual}'")]
    TenantMismatch {
        /// Tenant configured for the target service.
        expected: String,
        /// Tenant carried by the call.
        actual: String,
    },
    /// Tenant ID is malformed.
    #[error("invalid tenant ID: {0}")]
    InvalidTenant(String),
    /// Request ID is malformed.
    #[error("invalid request ID: {0}")]
    InvalidRequestId(String),
    /// Target service returned a non-success status.
    #[error("service returned {status}: {message}")]
    Status {
        /// HTTP status returned by the target.
        status: StatusCode,
        /// Machine code from the Problem Details body, when present.
        code: String,
        /// Safe human-readable message from the Problem Details body.
        message: String,
    },
    /// Response body could not be decoded into the expected DTO.
    #[error("failed to decode service response: {0}")]
    Decode(String),
}

impl From<ServiceClientError> for AppError {
    fn from(err: ServiceClientError) -> Self {
        match err {
            ServiceClientError::Status {
                status,
                code,
                message,
            } => app_error_from_status(status, &code, &message),
            ServiceClientError::MissingTenant => AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "TENANT_REQUIRED",
                message: "A tenant ID is required for this service call.".to_string(),
            },
            ServiceClientError::TenantMismatch { expected, actual } => {
                tracing::warn!(
                    expected_tenant = %expected,
                    actual_tenant = %actual,
                    "rejected service call with mismatched tenant"
                );
                AppError::Public {
                    status: StatusCode::FORBIDDEN,
                    code: "TENANT_MISMATCH",
                    message: "The service call tenant does not match the target tenant."
                        .to_string(),
                }
            }
            ServiceClientError::InvalidTenant(_) => AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "INVALID_TENANT",
                message: "The service call carried an invalid tenant ID.".to_string(),
            },
            ServiceClientError::InvalidRequestId(_) => AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "INVALID_REQUEST_ID",
                message: "The service call carried an invalid request ID.".to_string(),
            },
            ServiceClientError::Config(message) | ServiceClientError::Decode(message) => {
                tracing::error!(error = %message, "service client failure");
                AppError::internal("service call failed")
            }
            ServiceClientError::Transport(err) => match err {
                OutboundHttpError::Timeout => AppError::Public {
                    status: StatusCode::GATEWAY_TIMEOUT,
                    code: "SERVICE_TIMEOUT",
                    message: "The upstream service timed out.".to_string(),
                },
                OutboundHttpError::CircuitOpen => AppError::Public {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "SERVICE_UNAVAILABLE",
                    message: "The upstream service is unavailable.".to_string(),
                },
                other => {
                    tracing::error!(error = %other, "service transport failure");
                    AppError::internal("service call failed")
                }
            },
        }
    }
}

/// Map an upstream HTTP status into the shared [`AppError`] model.
fn app_error_from_status(status: StatusCode, code: &str, message: &str) -> AppError {
    match status {
        StatusCode::BAD_REQUEST => AppError::bad_request(message),
        StatusCode::UNAUTHORIZED => AppError::Unauthorized,
        StatusCode::FORBIDDEN => AppError::Forbidden,
        StatusCode::NOT_FOUND => AppError::not_found(message),
        StatusCode::CONFLICT => AppError::conflict(message),
        StatusCode::UNPROCESSABLE_ENTITY => AppError::Validation {
            details: Vec::new(),
        },
        status if status.is_server_error() => {
            tracing::error!(
                status = status.as_u16(),
                code,
                message,
                "upstream service error"
            );
            AppError::internal("upstream service error")
        }
        status => AppError::Public {
            status,
            code: "SERVICE_ERROR",
            message: message.to_string(),
        },
    }
}

fn validate_tenant(tenant: &str) -> Result<(), ServiceClientError> {
    let valid = !tenant.is_empty()
        && tenant.len() <= 128
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(ServiceClientError::InvalidTenant(tenant.to_string()))
    }
}

fn validate_header_value(field: &str, value: &str) -> Result<(), ServiceClientError> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
    if valid {
        Ok(())
    } else {
        Err(ServiceClientError::Config(format!(
            "invalid {field} header value"
        )))
    }
}

#[derive(Debug, Deserialize)]
struct ProblemBody {
    title: Option<String>,
    detail: Option<String>,
    code: Option<String>,
}

/// Typed HTTP client for one service target.
///
/// Wraps [`RumeClient`] (trace propagation, retries, timeouts, circuit breaker)
/// and adds service identity, tenant, API version, and `AppError` mapping.
#[derive(Debug, Clone)]
pub struct ServiceHttpClient {
    client: RumeClient,
    config: ServiceClientConfig,
    base_url: Url,
    circuit_breaker: Option<Arc<CircuitBreaker>>,
}

impl ServiceHttpClient {
    /// Builds a client from typed configuration.
    ///
    /// # Errors
    /// Returns [`ServiceClientError::Config`] for an invalid URL, empty
    /// identity/version, zero timeout, or zero retry attempts.
    pub fn new(config: ServiceClientConfig) -> Result<Self, ServiceClientError> {
        let base_url = Url::parse(&config.base_url).map_err(|err| {
            ServiceClientError::Config(format!("invalid base URL '{}': {err}", config.base_url))
        })?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(ServiceClientError::Config(
                "base URL must use http or https".to_string(),
            ));
        }
        if base_url.cannot_be_a_base()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
        {
            return Err(ServiceClientError::Config(
                "base URL must be an origin/prefix without query or fragment".to_string(),
            ));
        }
        validate_header_value("service identity", &config.service_identity)?;
        validate_header_value("api version", &config.api_version)?;
        if let Some(tenant) = &config.expected_tenant {
            validate_tenant(tenant)?;
        }
        if config.timeout.is_zero() {
            return Err(ServiceClientError::Config(
                "timeout must be greater than zero".to_string(),
            ));
        }
        if config.connect_timeout.is_zero() {
            return Err(ServiceClientError::Config(
                "connect timeout must be greater than zero".to_string(),
            ));
        }
        if config.retry.max_attempts == 0 {
            return Err(ServiceClientError::Config(
                "retry max_attempts must be at least 1".to_string(),
            ));
        }

        let circuit_breaker = config
            .circuit_breaker
            .clone()
            .map(|breaker_config| Arc::new(CircuitBreaker::new(breaker_config)));
        let mut builder = RumeClient::builder()
            .retry(config.retry.clone())
            .connect_timeout(config.connect_timeout)
            .attempt_timeout(config.timeout)
            .total_timeout(config.timeout);
        if config.allow_private_networks {
            builder = builder.allow_private_networks();
        }
        if let Some(breaker) = &circuit_breaker {
            builder = builder.circuit_breaker(Arc::clone(breaker));
        }
        let client = builder.build()?;

        Ok(Self {
            client,
            config,
            base_url,
            circuit_breaker,
        })
    }

    /// Returns the typed configuration.
    pub fn config(&self) -> &ServiceClientConfig {
        &self.config
    }

    /// Returns the underlying [`RumeClient`].
    pub fn rume_client(&self) -> &RumeClient {
        &self.client
    }

    /// Returns the per-target circuit breaker, when configured.
    pub fn circuit_breaker(&self) -> Option<&Arc<CircuitBreaker>> {
        self.circuit_breaker.as_ref()
    }

    /// Resolves `path` against the configured base URL, rejecting host overrides.
    fn url_for(&self, path: &str) -> Result<Url, ServiceClientError> {
        if !path.starts_with('/') || path.starts_with("//") || path.contains("://") {
            return Err(ServiceClientError::Config(format!(
                "service path must be an absolute path without a host, got '{path}'"
            )));
        }
        let mut url = self.base_url.clone();
        let prefix = url.path().trim_end_matches('/');
        url.set_path(&format!("{prefix}{path}"));
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    /// Performs a `GET` and decodes the JSON response.
    pub async fn get<Resp>(
        &self,
        path: &str,
        context: &ServiceCallContext,
    ) -> Result<Resp, ServiceClientError>
    where
        Resp: DeserializeOwned,
    {
        self.call::<(), Resp>(Method::GET, path, context, None)
            .await
    }

    /// Performs a `POST` with a JSON body and decodes the JSON response.
    pub async fn post<Req, Resp>(
        &self,
        path: &str,
        context: &ServiceCallContext,
        body: &Req,
    ) -> Result<Resp, ServiceClientError>
    where
        Req: Serialize + ?Sized,
        Resp: DeserializeOwned,
    {
        self.call(Method::POST, path, context, Some(body)).await
    }

    /// Performs a request with explicit method, optional JSON body, and context propagation.
    ///
    /// # Errors
    /// Fails closed on invalid context (tenant mismatch/missing tenant) before
    /// any network I/O, and maps upstream Problem Details into typed errors.
    pub async fn call<Req, Resp>(
        &self,
        method: Method,
        path: &str,
        context: &ServiceCallContext,
        body: Option<&Req>,
    ) -> Result<Resp, ServiceClientError>
    where
        Req: Serialize + ?Sized,
        Resp: DeserializeOwned,
    {
        context.validate(&self.config)?;
        let url = self.url_for(path)?;

        let mut request = self
            .client
            .request(method, url.as_str())
            .header(X_SERVICE_IDENTITY, &self.config.service_identity)
            .header(X_API_VERSION, &self.config.api_version);

        if let Some(request_id) = &context.request_id {
            request = request.header(X_REQUEST_ID.as_str(), request_id);
        }
        if let Some(trace) = &context.trace_context {
            request = request.header(TRACEPARENT.as_str(), &trace.traceparent);
            if let Some(tracestate) = &trace.tracestate {
                request = request.header(TRACESTATE.as_str(), tracestate);
            }
        }
        if let Some(tenant) = &context.tenant_id {
            request = request.header(X_TENANT_ID, tenant);
        }
        if let Some(subject) = &context.on_behalf_of {
            request = request.header(X_ON_BEHALF_OF, subject);
        }
        if let Some(body) = body {
            request = request.json(body);
        }

        let request = request
            .build()
            .map_err(|err| ServiceClientError::Transport(OutboundHttpError::Transport(err)))?;
        let response = self.client.execute(request).await?;
        let status = response.status();
        if !status.is_success() {
            let bytes = response
                .bytes()
                .await
                .map_err(|err| ServiceClientError::Transport(OutboundHttpError::Transport(err)))?;
            return Err(service_error_from_problem(status, &bytes));
        }
        response
            .json::<Resp>()
            .await
            .map_err(|err| ServiceClientError::Decode(err.to_string()))
    }
}

fn service_error_from_problem(status: StatusCode, body: &[u8]) -> ServiceClientError {
    let problem: Option<ProblemBody> = match serde_json::from_slice(body) {
        Ok(problem) => Some(problem),
        Err(err) => {
            // Why: the body is an untrusted upstream error payload; fall back to the
            // status line but keep the decode cause for diagnostics.
            tracing::debug!(error = %err, status = %status, "service error body is not a problem document");
            None
        }
    };
    let (code, message) = match problem {
        Some(problem) => (
            problem.code.unwrap_or_else(|| "SERVICE_ERROR".to_string()),
            problem
                .detail
                .or(problem.title)
                .unwrap_or_else(|| status.to_string()),
        ),
        None => ("SERVICE_ERROR".to_string(), status.to_string()),
    };
    ServiceClientError::Status {
        status,
        code,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::State;
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use rume_foundation::error::AppError;
    use serde::Deserialize;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
    struct Echo {
        value: String,
    }

    #[derive(Clone, Default)]
    struct PeerState {
        hits: Arc<AtomicUsize>,
        headers: Arc<Mutex<Option<HeaderMap>>>,
    }

    struct TestPeer {
        base_url: String,
        state: PeerState,
        shutdown: oneshot::Sender<()>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl TestPeer {
        async fn spawn() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind peer");
            let addr = listener.local_addr().expect("peer addr");
            let state = PeerState::default();

            async fn echo(
                State(state): State<PeerState>,
                headers: HeaderMap,
                body: String,
            ) -> axum::Json<Echo> {
                state.hits.fetch_add(1, Ordering::SeqCst);
                *state.headers.lock().expect("peer headers") = Some(headers);
                axum::Json(Echo { value: body })
            }

            async fn not_found() -> AppError {
                AppError::NotFound
            }

            async fn forbidden() -> AppError {
                AppError::Forbidden
            }

            let app = Router::new()
                .route("/echo", post(echo))
                .route("/missing", get(not_found))
                .route("/forbidden", get(forbidden))
                .with_state(state.clone());

            let (shutdown, rx) = oneshot::channel();
            let handle = tokio::spawn(async move {
                axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = rx.await;
                    })
                    .await
                    .expect("serve peer");
            });

            Self {
                base_url: format!("http://{addr}"),
                state,
                shutdown,
                handle,
            }
        }

        async fn shutdown(self) {
            let _ = self.shutdown.send(());
            self.handle.await.expect("peer task");
        }
    }

    #[test]
    fn config_validation_fails_closed() {
        for (url, identity) in [
            ("not a url", "svc"),
            ("ftp://example.com", "svc"),
            ("http://example.com", ""),
        ] {
            let err = ServiceClientConfig::try_new(url, identity).expect_err("invalid config");
            assert!(matches!(err, ServiceClientError::Config(_)));
        }

        let err = ServiceClientConfig::try_new("http://example.com", "svc")
            .expect("config")
            .with_timeout(Duration::ZERO)
            .expect_err("zero timeout");
        assert!(matches!(err, ServiceClientError::Config(_)));

        let err = ServiceClientConfig::try_new("http://example.com", "svc")
            .expect("config")
            .with_expected_tenant("")
            .expect_err("empty tenant");
        assert!(matches!(err, ServiceClientError::InvalidTenant(_)));
    }

    #[test]
    fn tenant_validation_fails_closed() {
        let config = ServiceClientConfig::try_new("http://example.com", "svc")
            .expect("config")
            .with_expected_tenant("acme")
            .expect("tenant")
            .with_tenant_requirement(TenantRequirement::Required);

        let err = ServiceCallContext::new()
            .validate(&config)
            .expect_err("missing tenant");
        assert!(matches!(err, ServiceClientError::MissingTenant));

        let err = ServiceCallContext::new()
            .with_tenant("other")
            .validate(&config)
            .expect_err("tenant mismatch");
        assert!(matches!(err, ServiceClientError::TenantMismatch { .. }));

        let err = ServiceCallContext::new()
            .with_tenant("bad tenant!")
            .validate(&config)
            .expect_err("invalid tenant");
        assert!(matches!(err, ServiceClientError::InvalidTenant(_)));

        ServiceCallContext::new()
            .with_tenant("acme")
            .validate(&config)
            .expect("matching tenant");
    }

    #[tokio::test]
    async fn http_client_propagates_context_and_maps_errors() {
        let peer = TestPeer::spawn().await;
        let client = ServiceHttpClient::new(
            ServiceClientConfig::try_new(peer.base_url.clone(), "orders-service")
                .expect("config")
                .with_private_networks()
                .with_expected_tenant("acme")
                .expect("tenant")
                .with_tenant_requirement(TenantRequirement::Required),
        )
        .expect("build client");

        let trace = TraceContext::generate();
        let context = ServiceCallContext::new()
            .with_request_id("req-http-1")
            .with_trace_context(trace.clone())
            .with_tenant("acme")
            .with_on_behalf_of("user-42");

        let echo: Echo = client
            .post("/echo", &context, &serde_json::json!({"ok": true}))
            .await
            .expect("echo call");
        assert_eq!(echo.value, "{\"ok\":true}");

        let headers = peer
            .state
            .headers
            .lock()
            .expect("peer headers")
            .clone()
            .expect("captured headers");
        assert_eq!(
            headers.get("traceparent").and_then(|v| v.to_str().ok()),
            Some(trace.traceparent.as_str())
        );
        assert_eq!(
            headers.get("x-request-id").and_then(|v| v.to_str().ok()),
            Some("req-http-1")
        );
        assert_eq!(
            headers.get("x-tenant-id").and_then(|v| v.to_str().ok()),
            Some("acme")
        );
        assert_eq!(
            headers
                .get("x-service-identity")
                .and_then(|v| v.to_str().ok()),
            Some("orders-service")
        );
        assert_eq!(
            headers.get("x-api-version").and_then(|v| v.to_str().ok()),
            Some(DEFAULT_API_VERSION)
        );
        assert_eq!(
            headers.get("x-on-behalf-of").and_then(|v| v.to_str().ok()),
            Some("user-42")
        );

        let not_found: Result<Echo, _> = client.get("/missing", &context).await;
        assert!(matches!(
            not_found.expect_err("404"),
            ServiceClientError::Status {
                status: StatusCode::NOT_FOUND,
                ..
            }
        ));

        let forbidden: Result<Echo, _> = client.get("/forbidden", &context).await;
        let app_err = AppError::from(forbidden.expect_err("403"));
        assert!(matches!(app_err, AppError::Forbidden));

        peer.shutdown().await;
    }

    #[tokio::test]
    async fn tenant_mismatch_is_rejected_before_network_io() {
        let peer = TestPeer::spawn().await;
        let client = ServiceHttpClient::new(
            ServiceClientConfig::try_new(peer.base_url.clone(), "orders-service")
                .expect("config")
                .with_private_networks()
                .with_expected_tenant("other")
                .expect("tenant"),
        )
        .expect("build client");

        let err = client
            .get::<Echo>("/echo", &ServiceCallContext::new().with_tenant("acme"))
            .await
            .expect_err("tenant mismatch");
        assert!(matches!(err, ServiceClientError::TenantMismatch { .. }));
        assert_eq!(peer.state.hits.load(Ordering::SeqCst), 0);

        peer.shutdown().await;
    }

    #[tokio::test]
    async fn path_must_not_override_host() {
        let client = ServiceHttpClient::new(
            ServiceClientConfig::try_new("http://example.com", "svc").expect("config"),
        )
        .expect("build client");
        let err = client
            .get::<Echo>("//evil.example/steal", &ServiceCallContext::new())
            .await
            .expect_err("host override rejected");
        assert!(matches!(err, ServiceClientError::Config(_)));
    }
}
