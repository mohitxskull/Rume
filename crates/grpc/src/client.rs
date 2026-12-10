//! Typed, reusable gRPC service-to-service transport over a tonic [`Channel`].
//!
//! [`GrpcTransport`] is the gRPC half of Rume's location-transparent module
//! calls. A consuming API trait implementation delegates to this transport, so
//! the call site never depends on the transport.
//!
//! Every call propagates the W3C `traceparent`/`tracestate`, `x-request-id`,
//! `x-tenant-id`, `x-service-identity`, and `x-api-version` metadata. Tenant
//! requirements are validated *before* the request is sent: a call with a
//! missing or mismatched tenant fails closed instead of leaking across tenants.

use std::time::Duration;

use axum::http::StatusCode;
use axum::http::uri::PathAndQuery;
use rume_foundation::RequestId;
use rume_foundation::error::AppError;
use rume_foundation::telemetry::is_valid_request_id;
use rume_observability::trace_context::TraceContext;
use tonic::codec::Codec;
use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Response};

use crate::error::status_to_app_error;
use crate::trace::RumeTraceInterceptor;

/// Tenant metadata forwarded on service calls.
pub const X_TENANT_ID: &str = "x-tenant-id";
/// Service identity metadata (mTLS identity or short-lived service token subject).
pub const X_SERVICE_IDENTITY: &str = "x-service-identity";
/// Contract/API version metadata.
pub const X_API_VERSION: &str = "x-api-version";
/// Optional delegated-user claim for service calls made on behalf of a user.
pub const X_ON_BEHALF_OF: &str = "x-on-behalf-of";

/// Default API version metadata value.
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

/// Bounded retry policy for idempotent gRPC calls.
///
/// Retries are attempted only when the call is explicitly marked idempotent
/// and the peer returned a retryable gRPC code. Non-idempotent calls always
/// run exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts including the first one. Must be at least 1.
    pub max_attempts: u32,
    /// Backoff before the second attempt; doubles per attempt.
    pub initial_backoff: Duration,
    /// Upper bound for a single backoff.
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 1,
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_secs(1),
        }
    }
}

/// Typed configuration for [`GrpcTransport`].
///
/// Fields are private and `service_identity` is validated by the fallible
/// constructor, so an empty identity cannot be represented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcTransportConfig {
    service_identity: String,
    api_version: String,
    expected_tenant: Option<String>,
    tenant_requirement: TenantRequirement,
    timeout: Duration,
    connect_timeout: Duration,
    retry: RetryPolicy,
}

impl GrpcTransportConfig {
    /// Creates a validated config for `service_identity` with safe defaults.
    ///
    /// # Errors
    /// Returns an opaque [`AppError`] when `service_identity` is empty or
    /// contains characters invalid in gRPC metadata.
    pub fn new(service_identity: impl Into<String>) -> Result<Self, AppError> {
        let config = Self {
            service_identity: service_identity.into(),
            api_version: DEFAULT_API_VERSION.to_string(),
            expected_tenant: None,
            tenant_requirement: TenantRequirement::Optional,
            timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(2),
            retry: RetryPolicy::default(),
        };
        validate_config(&config)?;
        Ok(config)
    }

    /// Sets the contract/API version sent in `x-api-version`.
    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Result<Self, AppError> {
        let api_version = api_version.into();
        validate_metadata_value("api version", &api_version)?;
        self.api_version = api_version;
        Ok(self)
    }

    /// Requires calls to carry exactly `tenant`.
    pub fn with_expected_tenant(mut self, tenant: impl Into<String>) -> Result<Self, AppError> {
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

    /// Sets the overall per-call timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, AppError> {
        if timeout.is_zero() {
            tracing::error!("gRPC transport timeout must be greater than zero");
            return Err(AppError::internal("invalid gRPC transport configuration"));
        }
        self.timeout = timeout;
        Ok(self)
    }

    /// Sets the TCP/TLS connect timeout.
    pub fn with_connect_timeout(mut self, connect_timeout: Duration) -> Result<Self, AppError> {
        if connect_timeout.is_zero() {
            tracing::error!("gRPC connect timeout must be greater than zero");
            return Err(AppError::internal("invalid gRPC transport configuration"));
        }
        self.connect_timeout = connect_timeout;
        Ok(self)
    }

    /// Sets the retry policy.
    pub fn with_retry(mut self, retry: RetryPolicy) -> Result<Self, AppError> {
        if retry.max_attempts == 0 {
            tracing::error!("gRPC retry max_attempts must be at least 1");
            return Err(AppError::internal("invalid gRPC transport configuration"));
        }
        self.retry = retry;
        Ok(self)
    }
}

/// Per-call context propagated to the target service.
#[derive(Debug, Clone, Default)]
pub struct GrpcCallContext {
    /// Request correlation ID (`x-request-id`). A valid ID is required when set.
    pub request_id: Option<String>,
    /// W3C trace context. When absent, the current span context or a fresh one is used.
    pub trace_context: Option<TraceContext>,
    /// Tenant ID (`x-tenant-id`).
    pub tenant_id: Option<String>,
    /// Delegated-user subject (`x-on-behalf-of`).
    pub on_behalf_of: Option<String>,
}

impl GrpcCallContext {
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
    pub fn validate(&self, config: &GrpcTransportConfig) -> Result<(), AppError> {
        if let Some(request_id) = &self.request_id
            && !is_valid_request_id(request_id)
        {
            return Err(AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "INVALID_REQUEST_ID",
                message: "The service call carried an invalid request ID.".to_string(),
            });
        }
        if let Some(trace) = &self.trace_context
            && !TraceContext::is_valid_traceparent(&trace.traceparent)
        {
            tracing::error!("invalid W3C traceparent in gRPC call context");
            return Err(AppError::internal("invalid gRPC call context"));
        }
        if let Some(tenant) = &self.tenant_id {
            validate_tenant(tenant)?;
        }
        if let Some(subject) = &self.on_behalf_of {
            validate_metadata_value("on-behalf-of", subject)?;
        }
        if config.tenant_requirement == TenantRequirement::Required && self.tenant_id.is_none() {
            return Err(AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "TENANT_REQUIRED",
                message: "A tenant ID is required for this service call.".to_string(),
            });
        }
        if let Some(expected) = &config.expected_tenant {
            match &self.tenant_id {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    tracing::warn!(
                        expected_tenant = %expected,
                        actual_tenant = %actual,
                        "rejected gRPC service call with mismatched tenant"
                    );
                    return Err(AppError::Public {
                        status: StatusCode::FORBIDDEN,
                        code: "TENANT_MISMATCH",
                        message: "The service call tenant does not match the target tenant."
                            .to_string(),
                    });
                }
                None => {
                    tracing::warn!(
                        expected_tenant = %expected,
                        actual_tenant = "<missing>",
                        "rejected gRPC service call with mismatched tenant"
                    );
                    return Err(AppError::Public {
                        status: StatusCode::FORBIDDEN,
                        code: "TENANT_MISMATCH",
                        message: "The service call tenant does not match the target tenant."
                            .to_string(),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Per-call options for [`GrpcTransport::unary`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GrpcCallOptions {
    /// Marks the RPC as safe to retry (idempotent).
    pub idempotent: bool,
    /// Per-call timeout override; defaults to `GrpcTransportConfig::timeout`.
    pub timeout: Option<Duration>,
}

impl GrpcCallOptions {
    /// Options for an idempotent call.
    pub fn idempotent() -> Self {
        Self {
            idempotent: true,
            timeout: None,
        }
    }

    /// Overrides the call timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// Typed gRPC client for one service target.
///
/// Wraps a tonic [`Channel`] and adds service identity, tenant/API version
/// propagation, per-call timeouts, bounded idempotent retries, and
/// [`AppError`] mapping.
#[derive(Debug, Clone)]
pub struct GrpcTransport {
    channel: Channel,
    config: GrpcTransportConfig,
}

impl GrpcTransport {
    /// Builds a transport around an existing channel.
    ///
    /// # Errors
    /// Returns an opaque [`AppError`] for an empty identity/version, an
    /// invalid tenant, or a zero timeout / retry attempt count.
    pub fn new(channel: Channel, config: GrpcTransportConfig) -> Result<Self, AppError> {
        validate_config(&config)?;
        Ok(Self { channel, config })
    }

    /// Connects to `endpoint` over TLS and builds a transport.
    ///
    /// The endpoint must use the `https` scheme; plaintext `http://` endpoints
    /// are rejected. Local development and tests can opt in to plaintext with
    /// [`GrpcTransport::connect_plaintext_insecure`].
    ///
    /// Connection failures are logged locally and returned as an opaque
    /// [`AppError`]; raw tonic/socket diagnostics never reach the caller.
    ///
    /// # Errors
    /// Returns an opaque [`AppError`] for invalid configuration, a non-TLS
    /// endpoint, or when the channel cannot be established.
    pub async fn connect(
        endpoint: Endpoint,
        config: GrpcTransportConfig,
    ) -> Result<Self, AppError> {
        Self::connect_with_options(endpoint, config, false).await
    }

    /// Connects to `endpoint` allowing plaintext `http://` (no TLS).
    ///
    /// This is an explicit opt-in for local development and tests only; never
    /// use it against a networked deployment.
    ///
    /// # Errors
    /// Returns an opaque [`AppError`] for invalid configuration or when the
    /// channel cannot be established.
    pub async fn connect_plaintext_insecure(
        endpoint: Endpoint,
        config: GrpcTransportConfig,
    ) -> Result<Self, AppError> {
        Self::connect_with_options(endpoint, config, true).await
    }

    async fn connect_with_options(
        endpoint: Endpoint,
        config: GrpcTransportConfig,
        allow_plaintext: bool,
    ) -> Result<Self, AppError> {
        validate_config(&config)?;
        if !allow_plaintext {
            let scheme = endpoint.uri().scheme_str();
            if scheme != Some("https") {
                tracing::error!(
                    scheme = scheme.unwrap_or("<none>"),
                    "rejected plaintext gRPC endpoint; use https or connect_plaintext_insecure"
                );
                return Err(AppError::internal("gRPC transport requires TLS"));
            }
        }
        let channel = endpoint
            .connect_timeout(config.connect_timeout)
            .connect()
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "failed to connect gRPC channel");
                AppError::internal("gRPC transport connection failed")
            })?;
        Self::new(channel, config)
    }

    /// Returns the underlying channel.
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// Returns the typed configuration.
    pub fn config(&self) -> &GrpcTransportConfig {
        &self.config
    }

    /// Performs one unary RPC with metadata propagation.
    ///
    /// `path` is the fully qualified gRPC method path (for example
    /// `/orders.v1.Orders/GetOrder`). Retries happen only when
    /// [`GrpcCallOptions::idempotent`] is set and the peer returned a
    /// retryable status, and never exceed [`RetryPolicy::max_attempts`].
    ///
    /// # Errors
    /// Fails closed on invalid context (tenant mismatch/missing tenant) before
    /// any network I/O, and maps peer statuses through
    /// [`crate::error::status_to_app_error`].
    pub async fn unary<M1, M2, C>(
        &self,
        path: &str,
        request: Request<M1>,
        context: &GrpcCallContext,
        codec: C,
        options: GrpcCallOptions,
    ) -> Result<Response<M2>, AppError>
    where
        M1: Clone + Send + Sync + 'static,
        M2: Send + Sync + 'static,
        C: Codec<Encode = M1, Decode = M2> + Clone,
    {
        context.validate(&self.config)?;

        let path: PathAndQuery = path.parse().map_err(|_| {
            tracing::error!(path, "invalid gRPC method path");
            AppError::internal("invalid gRPC method path")
        })?;
        if !path.as_str().starts_with('/') {
            tracing::error!(path = path.as_str(), "gRPC method path must be absolute");
            return Err(AppError::internal("invalid gRPC method path"));
        }

        let timeout = options.timeout.unwrap_or(self.config.timeout);
        if timeout.is_zero() {
            tracing::error!("gRPC call timeout must be greater than zero");
            return Err(AppError::internal("invalid gRPC call timeout"));
        }

        let mut request = request;
        inject_context(&self.config, context, request.metadata_mut());
        let (metadata, extensions, message) = request.into_parts();

        let max_attempts = if options.idempotent {
            self.config.retry.max_attempts.max(1)
        } else {
            1
        };
        // Why: `Instant + Duration` panics on overflow; a `Duration::MAX` timeout
        // means "no deadline", not a crash.
        let deadline = tokio::time::Instant::now().checked_add(timeout);
        let mut attempt: u32 = 0;

        loop {
            attempt += 1;
            let remaining = deadline
                .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                return Err(timeout_error());
            }

            let mut attempt_request =
                Request::from_parts(metadata.clone(), extensions.clone(), message.clone());
            if let Some(remaining) = remaining {
                attempt_request.set_timeout(remaining);
            }

            let mut grpc = tonic::client::Grpc::new(self.channel.clone());

            // Why: tonic's Channel is a tower Buffer; calling it without first
            // reserving capacity panics (`send_item` without `poll_reserve`).
            // Bound readiness by the same deadline as the call itself.
            let ready = match remaining {
                Some(remaining) => match tokio::time::timeout(remaining, grpc.ready()).await {
                    Ok(ready) => ready,
                    Err(_elapsed) => {
                        tracing::warn!("gRPC channel readiness timed out");
                        return Err(timeout_error());
                    }
                },
                None => grpc.ready().await,
            };
            if let Err(err) = ready {
                tracing::error!(error = %err, "gRPC channel failed readiness");
                return Err(AppError::internal("gRPC transport unavailable"));
            }

            let call = grpc.unary(attempt_request, path.clone(), codec.clone());

            let call = match remaining {
                Some(remaining) => match tokio::time::timeout(remaining, call).await {
                    Ok(call) => call,
                    Err(_elapsed) => {
                        tracing::warn!(
                            path = path.as_str(),
                            timeout_ms = timeout.as_millis() as u64,
                            "gRPC call timed out"
                        );
                        return Err(timeout_error());
                    }
                },
                None => call.await,
            };
            match call {
                Ok(response) => return Ok(response),
                Err(status) => {
                    // Why: the per-attempt `grpc-timeout` header can surface a
                    // peer-side cancellation/deadline at the same instant as our
                    // outer deadline. Once the deadline has elapsed, report the
                    // transport timeout contract rather than a peer status.
                    if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                        tracing::warn!(
                            path = path.as_str(),
                            grpc.code = ?status.code(),
                            "gRPC call deadline exceeded"
                        );
                        return Err(timeout_error());
                    }
                    if attempt < max_attempts && is_retryable_status(&status) {
                        let delay = retry_delay(&self.config.retry, attempt);
                        tracing::warn!(
                            grpc.code = ?status.code(),
                            attempt,
                            "retrying idempotent gRPC call"
                        );
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        continue;
                    }
                    return Err(status_to_app_error(&status));
                }
            }
        }
    }
}

fn timeout_error() -> AppError {
    AppError::Public {
        status: StatusCode::GATEWAY_TIMEOUT,
        code: "SERVICE_TIMEOUT",
        message: "The upstream service timed out.".to_string(),
    }
}

fn is_retryable_status(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unavailable | tonic::Code::ResourceExhausted | tonic::Code::Aborted
    )
}

fn retry_delay(policy: &RetryPolicy, attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(16);
    let factor = 1u32 << exponent;
    policy
        .initial_backoff
        .saturating_mul(factor)
        .min(policy.max_backoff)
}

fn inject_context(
    config: &GrpcTransportConfig,
    context: &GrpcCallContext,
    metadata: &mut MetadataMap,
) {
    let trace = context
        .trace_context
        .clone()
        .or_else(TraceContext::current)
        .unwrap_or_else(TraceContext::generate);
    RumeTraceInterceptor::inject_into_metadata(&trace, metadata);

    let request_id = context
        .request_id
        .as_deref()
        .map(RequestId::from)
        .unwrap_or_else(RequestId::generate);
    RumeTraceInterceptor::inject_request_id(&request_id, metadata);

    insert_metadata(metadata, X_SERVICE_IDENTITY, &config.service_identity);
    insert_metadata(metadata, X_API_VERSION, &config.api_version);
    set_or_remove_metadata(metadata, X_TENANT_ID, context.tenant_id.as_deref());
    set_or_remove_metadata(metadata, X_ON_BEHALF_OF, context.on_behalf_of.as_deref());
}

/// Inserts `value` under `key`, or removes any pre-existing entry when absent.
///
/// Why: caller-supplied metadata must never smuggle a tenant or delegated
/// subject into a call whose context does not carry one.
fn set_or_remove_metadata(metadata: &mut MetadataMap, key: &'static str, value: Option<&str>) {
    match value {
        Some(value) => insert_metadata(metadata, key, value),
        None => {
            let _ = metadata.remove(MetadataKey::from_static(key));
        }
    }
}

fn insert_metadata(metadata: &mut MetadataMap, key: &'static str, value: &str) {
    match MetadataValue::try_from(value) {
        Ok(value) => {
            metadata.insert(MetadataKey::from_static(key), value);
        }
        Err(_) => {
            tracing::warn!(header = key, "dropping invalid gRPC metadata value");
        }
    }
}

fn validate_config(config: &GrpcTransportConfig) -> Result<(), AppError> {
    validate_metadata_value("service identity", &config.service_identity)?;
    validate_metadata_value("api version", &config.api_version)?;
    if let Some(tenant) = &config.expected_tenant {
        validate_tenant(tenant)?;
    }
    if config.timeout.is_zero() {
        tracing::error!("gRPC transport timeout must be greater than zero");
        return Err(AppError::internal("invalid gRPC transport configuration"));
    }
    if config.connect_timeout.is_zero() {
        tracing::error!("gRPC connect timeout must be greater than zero");
        return Err(AppError::internal("invalid gRPC transport configuration"));
    }
    if config.retry.max_attempts == 0 {
        tracing::error!("gRPC retry max_attempts must be at least 1");
        return Err(AppError::internal("invalid gRPC transport configuration"));
    }
    Ok(())
}

fn validate_tenant(tenant: &str) -> Result<(), AppError> {
    let valid = !tenant.is_empty()
        && tenant.len() <= 128
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        tracing::warn!(tenant_len = tenant.len(), "rejected invalid tenant ID");
        Err(AppError::Public {
            status: StatusCode::BAD_REQUEST,
            code: "INVALID_TENANT",
            message: "The service call carried an invalid tenant ID.".to_string(),
        })
    }
}

fn validate_metadata_value(field: &str, value: &str) -> Result<(), AppError> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ');
    if valid {
        Ok(())
    } else {
        tracing::error!(field, "invalid gRPC metadata value");
        Err(AppError::internal("invalid gRPC transport configuration"))
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::future::Future;
    use std::marker::PhantomData;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use axum::http::{Request as HttpRequest, Response as HttpResponse};
    use tokio::sync::{Notify, oneshot};
    use tonic::body::Body as TonicBody;
    use tonic::codec::{DecodeBuf, Decoder, EncodeBuf, Encoder};
    use tonic::server::{NamedService, UnaryService};
    use tonic::transport::Server;
    use tonic::transport::server::TcpIncoming;
    use tonic::{Code, Status};
    use tower::Service;

    use super::*;

    #[derive(Clone, PartialEq, prost::Message)]
    struct EchoRequest {
        #[prost(string, tag = "1")]
        value: String,
        #[prost(int32, tag = "2")]
        fail_code: i32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct EchoResponse {
        #[prost(string, tag = "1")]
        value: String,
    }

    struct TestCodec<E, D>(PhantomData<(E, D)>);

    impl<E, D> TestCodec<E, D> {
        fn new() -> Self {
            Self(PhantomData)
        }
    }

    impl<E, D> Clone for TestCodec<E, D> {
        fn clone(&self) -> Self {
            Self::new()
        }
    }

    struct TestEncoder<E>(PhantomData<E>);
    struct TestDecoder<D>(PhantomData<D>);

    impl<E> Encoder for TestEncoder<E>
    where
        E: prost::Message,
    {
        type Item = E;
        type Error = Status;

        fn encode(&mut self, item: E, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
            item.encode(dst)
                .map_err(|err| Status::internal(format!("encode failed: {err}")))
        }
    }

    impl<D> Decoder for TestDecoder<D>
    where
        D: prost::Message + Default,
    {
        type Item = D;
        type Error = Status;

        fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<D>, Status> {
            D::decode(src)
                .map(Some)
                .map_err(|err| Status::internal(format!("decode failed: {err}")))
        }
    }

    impl<E, D> Codec for TestCodec<E, D>
    where
        E: prost::Message + Send + 'static,
        D: prost::Message + Default + Send + 'static,
    {
        type Encode = E;
        type Decode = D;
        type Encoder = TestEncoder<E>;
        type Decoder = TestDecoder<D>;

        fn encoder(&mut self) -> Self::Encoder {
            TestEncoder(PhantomData)
        }

        fn decoder(&mut self) -> Self::Decoder {
            TestDecoder(PhantomData)
        }
    }

    struct ServerState {
        calls: AtomicUsize,
        fail_remaining: AtomicUsize,
        hold: AtomicBool,
        entered: Notify,
        release: Notify,
        received: Mutex<Vec<MetadataMap>>,
    }

    impl ServerState {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail_remaining: AtomicUsize::new(0),
                hold: AtomicBool::new(false),
                entered: Notify::new(),
                release: Notify::new(),
                received: Mutex::new(Vec::new()),
            }
        }

        fn fail_next(&self, count: usize) {
            self.fail_remaining.store(count, Ordering::SeqCst);
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn last_metadata(&self) -> MetadataMap {
            self.received
                .lock()
                .expect("metadata lock")
                .last()
                .cloned()
                .expect("captured metadata")
        }

        fn hold(&self) {
            self.hold.store(true, Ordering::SeqCst);
        }

        fn release(&self) {
            self.hold.store(false, Ordering::SeqCst);
            self.release.notify_one();
        }
    }

    #[derive(Clone)]
    struct EchoServer {
        state: Arc<ServerState>,
    }

    impl NamedService for EchoServer {
        const NAME: &'static str = "rume.test.Echo";
    }

    impl Service<HttpRequest<TonicBody>> for EchoServer {
        type Response = HttpResponse<TonicBody>;
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: HttpRequest<TonicBody>) -> Self::Future {
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                let mut grpc =
                    tonic::server::Grpc::new(TestCodec::<EchoResponse, EchoRequest>::new());
                Ok(grpc.unary(EchoHandler { state }, req).await)
            })
        }
    }

    struct EchoHandler {
        state: Arc<ServerState>,
    }

    impl UnaryService<EchoRequest> for EchoHandler {
        type Response = EchoResponse;
        type Future = Pin<Box<dyn Future<Output = Result<Response<EchoResponse>, Status>> + Send>>;

        fn call(&mut self, request: Request<EchoRequest>) -> Self::Future {
            let state = Arc::clone(&self.state);
            Box::pin(async move {
                state.calls.fetch_add(1, Ordering::SeqCst);
                state
                    .received
                    .lock()
                    .expect("metadata lock")
                    .push(request.metadata().clone());
                state.entered.notify_one();

                let message = request.into_inner();
                if state.hold.load(Ordering::SeqCst) {
                    state.release.notified().await;
                }

                let remaining = state.fail_remaining.load(Ordering::SeqCst);
                if remaining > 0 {
                    state.fail_remaining.fetch_sub(1, Ordering::SeqCst);
                    return Err(Status::unavailable("backend unavailable"));
                }
                if message.fail_code != 0 {
                    return Err(Status::new(
                        Code::from(message.fail_code),
                        "requested failure",
                    ));
                }
                Ok(Response::new(EchoResponse {
                    value: message.value,
                }))
            })
        }
    }

    struct TestServer {
        addr: SocketAddr,
        state: Arc<ServerState>,
        shutdown: Option<oneshot::Sender<()>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        async fn spawn() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test server");
            let addr = listener.local_addr().expect("test server address");
            let state = Arc::new(ServerState::new());
            let (shutdown, shutdown_rx) = oneshot::channel();
            let service = EchoServer {
                state: Arc::clone(&state),
            };
            let handle = tokio::spawn(async move {
                Server::builder()
                    .add_service(service)
                    .serve_with_incoming_shutdown(TcpIncoming::from(listener), async {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .expect("test gRPC server");
            });
            Self {
                addr,
                state,
                shutdown: Some(shutdown),
                handle,
            }
        }

        async fn channel(&self) -> Channel {
            Channel::from_shared(format!("http://{}", self.addr))
                .expect("valid test endpoint")
                .connect()
                .await
                .expect("connect test channel")
        }

        async fn shutdown(mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            self.handle.await.expect("test server task");
        }
    }

    fn config() -> GrpcTransportConfig {
        GrpcTransportConfig::new("orders-service")
            .expect("valid config")
            .with_expected_tenant("acme")
            .expect("valid tenant")
            .with_tenant_requirement(TenantRequirement::Required)
            .with_timeout(Duration::from_secs(5))
            .expect("valid timeout")
            .with_retry(RetryPolicy {
                max_attempts: 3,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            })
            .expect("valid retry policy")
    }

    fn call_context() -> GrpcCallContext {
        GrpcCallContext::new().with_tenant("acme")
    }

    fn echo(value: &str, fail_code: Code) -> EchoRequest {
        EchoRequest {
            value: value.to_string(),
            fail_code: i32::from(fail_code),
        }
    }

    const ECHO_PATH: &str = "/rume.test.Echo/Echo";

    #[tokio::test]
    async fn connect_rejects_plaintext_http_by_default() {
        // Scheme validation runs before any I/O, so nothing listens on port 1.
        let endpoint = Endpoint::from_static("http://127.0.0.1:1");
        let err = GrpcTransport::connect(endpoint, config())
            .await
            .expect_err("plaintext endpoint must be rejected by default");
        assert!(matches!(err, AppError::Internal { .. }));
    }

    #[tokio::test]
    async fn inject_context_strips_stale_tenant_and_delegation_metadata_when_absent() {
        let server = TestServer::spawn().await;
        let transport = GrpcTransport::new(
            server.channel().await,
            GrpcTransportConfig::new("orders-service").expect("valid config"),
        )
        .expect("transport");

        let mut request = Request::new(echo("hello", Code::Ok));
        request.metadata_mut().insert(
            MetadataKey::from_static(X_TENANT_ID),
            MetadataValue::try_from("stale-tenant").expect("valid metadata"),
        );
        request.metadata_mut().insert(
            MetadataKey::from_static(X_ON_BEHALF_OF),
            MetadataValue::try_from("stale-user").expect("valid metadata"),
        );

        transport
            .unary(
                ECHO_PATH,
                request,
                &GrpcCallContext::new(),
                TestCodec::<EchoRequest, EchoResponse>::new(),
                GrpcCallOptions::default(),
            )
            .await
            .expect("echo call");

        let metadata = server.state.last_metadata();
        assert!(
            metadata.get(X_TENANT_ID).is_none(),
            "pre-existing tenant metadata must be stripped when the context has none"
        );
        assert!(
            metadata.get(X_ON_BEHALF_OF).is_none(),
            "pre-existing delegation metadata must be stripped when the context has none"
        );
        assert_eq!(
            metadata
                .get(X_SERVICE_IDENTITY)
                .and_then(|value| value.to_str().ok()),
            Some("orders-service")
        );

        drop(transport);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn inject_context_overwrites_stale_metadata_when_present() {
        let server = TestServer::spawn().await;
        let transport = GrpcTransport::new(
            server.channel().await,
            GrpcTransportConfig::new("orders-service").expect("valid config"),
        )
        .expect("transport");

        let mut request = Request::new(echo("hello", Code::Ok));
        request.metadata_mut().insert(
            MetadataKey::from_static(X_TENANT_ID),
            MetadataValue::try_from("stale-tenant").expect("valid metadata"),
        );
        request.metadata_mut().insert(
            MetadataKey::from_static(X_ON_BEHALF_OF),
            MetadataValue::try_from("stale-user").expect("valid metadata"),
        );

        let context = GrpcCallContext::new()
            .with_tenant("acme")
            .with_on_behalf_of("user-42");
        transport
            .unary(
                ECHO_PATH,
                request,
                &context,
                TestCodec::<EchoRequest, EchoResponse>::new(),
                GrpcCallOptions::default(),
            )
            .await
            .expect("echo call");

        let metadata = server.state.last_metadata();
        assert_eq!(
            metadata
                .get(X_TENANT_ID)
                .and_then(|value| value.to_str().ok()),
            Some("acme")
        );
        assert_eq!(
            metadata
                .get(X_ON_BEHALF_OF)
                .and_then(|value| value.to_str().ok()),
            Some("user-42")
        );

        drop(transport);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn config_and_context_validation_fails_closed() {
        let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();

        let err = GrpcTransportConfig::new("").expect_err("empty identity");
        assert!(matches!(err, AppError::Internal { .. }));

        let mut bad = config();
        bad.timeout = Duration::ZERO;
        assert!(GrpcTransport::new(channel.clone(), bad).is_err());

        let mut bad = config();
        bad.retry.max_attempts = 0;
        assert!(GrpcTransport::new(channel.clone(), bad).is_err());

        let mut bad = config();
        bad.expected_tenant = Some(String::new());
        let err = GrpcTransport::new(channel, bad).expect_err("empty tenant");
        assert!(matches!(
            err,
            AppError::Public {
                code: "INVALID_TENANT",
                ..
            }
        ));

        let err = call_context()
            .with_request_id("bad id!")
            .validate(&config())
            .expect_err("invalid request id");
        assert!(matches!(
            err,
            AppError::Public {
                code: "INVALID_REQUEST_ID",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn propagates_metadata_on_real_in_process_tonic_server() {
        let server = TestServer::spawn().await;
        let transport = GrpcTransport::new(server.channel().await, config()).expect("transport");

        let trace = TraceContext {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_string(),
            tracestate: Some("rojo=1".to_string()),
        };
        let context = GrpcCallContext::new()
            .with_request_id("req-grpc-1")
            .with_trace_context(trace.clone())
            .with_tenant("acme")
            .with_on_behalf_of("user-42");

        let response = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("hello", Code::Ok)),
                &context,
                TestCodec::<EchoRequest, EchoResponse>::new(),
                GrpcCallOptions::default(),
            )
            .await
            .expect("echo call");
        assert_eq!(response.into_inner().value, "hello");

        let metadata = server.state.last_metadata();
        assert_eq!(
            metadata.get("traceparent").and_then(|v| v.to_str().ok()),
            Some(trace.traceparent.as_str())
        );
        assert_eq!(
            metadata.get("tracestate").and_then(|v| v.to_str().ok()),
            Some("rojo=1")
        );
        assert_eq!(
            metadata.get("x-request-id").and_then(|v| v.to_str().ok()),
            Some("req-grpc-1")
        );
        assert_eq!(
            metadata.get("x-tenant-id").and_then(|v| v.to_str().ok()),
            Some("acme")
        );
        assert_eq!(
            metadata
                .get("x-service-identity")
                .and_then(|v| v.to_str().ok()),
            Some("orders-service")
        );
        assert_eq!(
            metadata.get("x-api-version").and_then(|v| v.to_str().ok()),
            Some(DEFAULT_API_VERSION)
        );
        assert_eq!(
            metadata.get("x-on-behalf-of").and_then(|v| v.to_str().ok()),
            Some("user-42")
        );

        drop(transport);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn tenant_errors_win_before_any_connect_attempt() {
        // Nothing listens on port 1: without pre-flight validation the call
        // would surface UNAVAILABLE instead of a tenant error.
        let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();
        let transport = GrpcTransport::new(channel, config()).expect("transport");
        let codec = TestCodec::<EchoRequest, EchoResponse>::new();

        let err = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("x", Code::Ok)),
                &GrpcCallContext::new().with_tenant("other"),
                codec.clone(),
                GrpcCallOptions::default(),
            )
            .await
            .expect_err("tenant mismatch");
        assert!(matches!(
            err,
            AppError::Public {
                status: StatusCode::FORBIDDEN,
                code: "TENANT_MISMATCH",
                ..
            }
        ));

        let err = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("x", Code::Ok)),
                &GrpcCallContext::new().with_tenant("bad tenant!"),
                codec.clone(),
                GrpcCallOptions::default(),
            )
            .await
            .expect_err("invalid tenant");
        assert!(matches!(
            err,
            AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "INVALID_TENANT",
                ..
            }
        ));

        let err = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("x", Code::Ok)),
                &GrpcCallContext::new(),
                codec,
                GrpcCallOptions::default(),
            )
            .await
            .expect_err("missing tenant");
        assert!(matches!(
            err,
            AppError::Public {
                status: StatusCode::BAD_REQUEST,
                code: "TENANT_REQUIRED",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn timeout_maps_to_gateway_timeout_under_paused_time() {
        let server = TestServer::spawn().await;
        let transport = GrpcTransport::new(server.channel().await, config()).expect("transport");
        server.state.hold();

        let call = tokio::spawn({
            let context = call_context();
            async move {
                transport
                    .unary(
                        ECHO_PATH,
                        Request::new(echo("slow", Code::Ok)),
                        &context,
                        TestCodec::<EchoRequest, EchoResponse>::new(),
                        GrpcCallOptions::default().with_timeout(Duration::from_secs(60)),
                    )
                    .await
            }
        });

        // Deterministically wait until the slow handler is running (no sleep),
        // then freeze time so the call's deadline is the only pending timer.
        server.state.entered.notified().await;
        tokio::time::pause();
        let err = call.await.expect("call task").expect_err("timeout");
        assert!(
            matches!(
                err,
                AppError::Public {
                    status: StatusCode::GATEWAY_TIMEOUT,
                    code: "SERVICE_TIMEOUT",
                    ..
                }
            ),
            "expected SERVICE_TIMEOUT, got: {err:?}"
        );

        server.state.release();
        tokio::time::resume();
        server.shutdown().await;
    }

    #[tokio::test]
    async fn retries_are_bounded_and_only_for_idempotent_calls() {
        let server = TestServer::spawn().await;
        let transport = GrpcTransport::new(server.channel().await, config()).expect("transport");
        let codec = TestCodec::<EchoRequest, EchoResponse>::new();

        server.state.fail_next(1);
        let response = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("retry", Code::Ok)),
                &call_context(),
                codec.clone(),
                GrpcCallOptions::idempotent(),
            )
            .await
            .expect("eventual success");
        assert_eq!(response.into_inner().value, "retry");
        assert_eq!(server.state.calls(), 2);

        server.state.fail_next(1);
        let err = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("once", Code::Ok)),
                &call_context(),
                codec.clone(),
                GrpcCallOptions::default(),
            )
            .await
            .expect_err("non-idempotent call is not retried");
        assert!(matches!(
            err,
            AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                ..
            }
        ));
        assert_eq!(server.state.calls(), 3);

        server.state.fail_next(10);
        let err = transport
            .unary(
                ECHO_PATH,
                Request::new(echo("bounded", Code::Ok)),
                &call_context(),
                codec,
                GrpcCallOptions::idempotent(),
            )
            .await
            .expect_err("retries are bounded");
        assert!(matches!(
            err,
            AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                ..
            }
        ));
        assert_eq!(server.state.calls(), 6);

        drop(transport);
        server.shutdown().await;
    }

    type ApiFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

    /// Object-safe DTO-level API used by the transport contract suite.
    trait EchoApi: Send + Sync {
        fn echo(&self, request: EchoRequest) -> ApiFuture<'_, Result<EchoResponse, AppError>>;
    }

    struct InProcessEcho;

    impl EchoApi for InProcessEcho {
        fn echo(&self, request: EchoRequest) -> ApiFuture<'_, Result<EchoResponse, AppError>> {
            Box::pin(async move {
                match request.fail_code {
                    0 => Ok(EchoResponse {
                        value: request.value,
                    }),
                    code if code == i32::from(Code::NotFound) => Err(AppError::NotFound),
                    code if code == i32::from(Code::InvalidArgument) => {
                        Err(AppError::bad_request("invalid echo"))
                    }
                    _ => Err(AppError::internal("in-process echo failure")),
                }
            })
        }
    }

    struct GrpcEcho {
        transport: GrpcTransport,
    }

    impl EchoApi for GrpcEcho {
        fn echo(&self, request: EchoRequest) -> ApiFuture<'_, Result<EchoResponse, AppError>> {
            Box::pin(async move {
                let response = self
                    .transport
                    .unary(
                        ECHO_PATH,
                        Request::new(request),
                        &GrpcCallContext::new().with_tenant("acme"),
                        TestCodec::<EchoRequest, EchoResponse>::new(),
                        GrpcCallOptions::default(),
                    )
                    .await?;
                Ok(response.into_inner())
            })
        }
    }

    async fn run_echo_contract(api: &dyn EchoApi) {
        let ok = api.echo(echo("hello", Code::Ok)).await.expect("echo");
        assert_eq!(ok.value, "hello");

        let missing = api
            .echo(echo("", Code::NotFound))
            .await
            .expect_err("not found");
        assert_eq!(missing.status_code(), StatusCode::NOT_FOUND);

        let invalid = api
            .echo(echo("", Code::InvalidArgument))
            .await
            .expect_err("invalid argument");
        assert_eq!(invalid.status_code(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn same_dto_contract_suite_runs_against_in_process_and_grpc_transports() {
        let server = TestServer::spawn().await;
        let transport = GrpcTransport::new(server.channel().await, config()).expect("transport");
        let grpc = GrpcEcho { transport };

        run_echo_contract(&InProcessEcho).await;
        run_echo_contract(&grpc).await;

        drop(grpc);
        server.shutdown().await;
    }
}
