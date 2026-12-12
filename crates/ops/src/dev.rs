//! Development-only instrumentation endpoints (`/_rume/dev`).
//!
//! The dev surface is opt-in, bearer-token authenticated, and refuses to mount
//! in production. It exposes the application manifest, runtime info, health,
//! and a bounded ring of recent request traces for the `rume dev` dashboard.
//!
//! Unlike the ops surface, this is intended for the developer's machine and
//! the CLI dashboard. It never includes secrets: the manifest is redacted and
//! traces carry only method, path, status, timing, and IDs.

use rume_foundation::time::MonotonicInstant;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Extension;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rume_foundation::error::{ExposeSecret, SecretString};
use rume_foundation::health::{HealthChecks, HealthReport};
use rume_foundation::runtime::RuntimeRole;
use rume_foundation::state::{Availability, Environment, Lifecycle};
use rume_foundation::util::safe_equal;
use rume_manifest::Manifest;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// Default mount path.
pub const DEFAULT_PATH: &str = "/_rume/dev";

/// Default number of retained request traces.
pub const DEFAULT_TRACE_CAPACITY: usize = 500;

/// Configuration for the development instrumentation surface.
#[derive(Clone)]
pub struct DevConfig {
    path: String,
    token: SecretString,
    trace_capacity: usize,
}

impl std::fmt::Debug for DevConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevConfig")
            .field("path", &self.path)
            .field("token", &"<redacted>")
            .field("trace_capacity", &self.trace_capacity)
            .finish()
    }
}

impl DevConfig {
    /// Creates a config at `path`. A token is required before mounting.
    pub fn at(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            token: SecretString::from(String::new()),
            trace_capacity: DEFAULT_TRACE_CAPACITY,
        }
    }

    /// Requires `Authorization: Bearer <token>`.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = SecretString::from(token.into());
        self
    }

    /// Sets how many request traces are retained.
    pub fn trace_capacity(mut self, capacity: usize) -> Self {
        self.trace_capacity = capacity.max(1);
        self
    }

    /// Builds a dev config from `RUME_DEV_TOKEN` / `RUME_DASHBOARD_PATH`.
    ///
    /// `rume dev` sets `RUME_DEV_TOKEN` for its child processes, so the
    /// dashboard endpoints activate without app boilerplate. The router still
    /// refuses to mount in production and still requires the token.
    pub fn from_env() -> Option<Self> {
        let token = std::env::var("RUME_DEV_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())?;
        let path =
            std::env::var("RUME_DASHBOARD_PATH").unwrap_or_else(|_| DEFAULT_PATH.to_string());
        Some(Self::at(path).token(token))
    }

    /// Configured base path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Configured trace ring capacity.
    pub fn capacity(&self) -> usize {
        self.trace_capacity
    }

    /// Validates the path, token, and environment.
    pub fn validate(&self, environment: &Environment) -> Result<(), DevConfigError> {
        // Why: an explicit allowlist; a typo like "stagging" must not enable the
        // developer surface, and production is only one of the rejected names.
        if !matches!(
            environment.name(),
            "development" | "dev" | "develop" | "local" | "test" | "testing"
        ) {
            return Err(if environment.in_production() {
                DevConfigError::Production
            } else {
                DevConfigError::Environment {
                    name: environment.name().to_string(),
                }
            });
        }
        if self.token.expose_secret().trim().is_empty() {
            return Err(DevConfigError::MissingToken);
        }
        if rume_http::routing::normalize_mount_path(&self.path).is_err() {
            return Err(DevConfigError::InvalidPath {
                path: self.path.clone(),
            });
        }
        Ok(())
    }
}

/// Errors returned while configuring the dev surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevConfigError {
    /// The dev surface was requested in production.
    Production,
    /// The dev surface was requested in an environment that is not
    /// development, local or test.
    Environment {
        /// Offending environment name.
        name: String,
    },
    /// No bearer token was configured.
    MissingToken,
    /// The base path is invalid.
    InvalidPath {
        /// Offending path.
        path: String,
    },
}

impl std::fmt::Display for DevConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Production => {
                f.write_str("dev instrumentation must not be mounted in production")
            }
            Self::Environment { name } => write!(
                f,
                "dev instrumentation is only allowed in development, local or test (got '{name}')"
            ),
            Self::MissingToken => {
                f.write_str("dev instrumentation requires a token: call DevConfig::token(...)")
            }
            Self::InvalidPath { path } => write!(
                f,
                "invalid dev path '{path}': must start with '/', be non-root, and contain no '..' or ':'"
            ),
        }
    }
}

impl std::error::Error for DevConfigError {}

/// One recorded HTTP request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestTrace {
    /// Monotonic record ID.
    pub id: u64,
    /// HTTP method.
    pub method: String,
    /// Request path.
    pub path: String,
    /// Response status.
    pub status: u16,
    /// Handler duration in milliseconds.
    pub duration_ms: u64,
    /// Request ID attached by the observability layer, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// W3C trace ID, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Wall-clock timestamp (UNIX milliseconds).
    pub at_unix_ms: i64,
}

struct DevInner {
    manifest: Manifest,
    availability: Availability,
    lifecycle: Lifecycle,
    health_checks: HealthChecks,
    role: RuntimeRole,
    environment: String,
    path: String,
    traces: Mutex<VecDeque<RequestTrace>>,
    capacity: usize,
    next_id: AtomicU64,
    probes: std::collections::BTreeMap<&'static str, Arc<dyn rume_foundation::runtime::DevProbe>>,
}

/// Settings for the dev instrumentation surface.
#[derive(Debug, Clone)]
pub struct DevSurfaceConfig {
    /// Runtime role reported by the dashboard.
    pub role: RuntimeRole,
    /// Base path of the dev endpoints.
    pub path: String,
    /// Number of retained request traces.
    pub capacity: usize,
    /// Registered diagnostic probes.
    pub probes:
        std::collections::BTreeMap<&'static str, Arc<dyn rume_foundation::runtime::DevProbe>>,
}

impl DevSurfaceConfig {
    /// Creates a surface config with the default trace capacity and no probes.
    pub fn new(role: RuntimeRole, path: impl Into<String>) -> Self {
        Self {
            role,
            path: path.into(),
            capacity: DEFAULT_TRACE_CAPACITY,
            probes: std::collections::BTreeMap::new(),
        }
    }

    /// Sets the trace ring capacity.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity.max(1);
        self
    }

    /// Attaches registered probes.
    pub fn with_probes(
        mut self,
        probes: std::collections::BTreeMap<
            &'static str,
            Arc<dyn rume_foundation::runtime::DevProbe>,
        >,
    ) -> Self {
        self.probes = probes;
        self
    }
}

/// Shared state for the dev endpoints and the request recorder.
#[derive(Clone)]
pub struct DevState {
    inner: Arc<DevInner>,
    started: MonotonicInstant,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl DevState {
    /// Creates dev state from the application registries and surface settings.
    pub fn new(
        manifest: Manifest,
        availability: Availability,
        lifecycle: Lifecycle,
        health_checks: HealthChecks,
        surface: DevSurfaceConfig,
        environment: Environment,
    ) -> Self {
        let DevSurfaceConfig {
            role,
            path,
            capacity,
            probes,
        } = surface;
        let clock: std::sync::Arc<dyn rume_foundation::time::Clock> =
            std::sync::Arc::new(rume_foundation::time::SystemClock);
        let started = clock.monotonic_now();
        Self {
            inner: Arc::new(DevInner {
                manifest,
                availability,
                lifecycle,
                health_checks,
                role,
                environment: environment.name().to_string(),
                path,
                traces: Mutex::new(VecDeque::with_capacity(capacity)),
                capacity: capacity.max(1),
                next_id: AtomicU64::new(1),
                probes,
            }),
            started,
            clock,
        }
    }

    /// Uses `clock` for the start instant, uptime and request trace timestamps.
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.started = clock.monotonic_now();
        self.clock = clock;
        self
    }

    /// Base path of the dev surface.
    pub fn path(&self) -> &str {
        &self.inner.path
    }

    /// Records a completed request, evicting the oldest beyond capacity.
    pub async fn record(&self, mut trace: RequestTrace) {
        trace.id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut traces = self.inner.traces.lock().await;
        traces.push_front(trace);
        traces.truncate(self.inner.capacity);
    }

    /// Returns up to `limit` traces, newest first.
    pub async fn traces(&self, limit: usize) -> Vec<RequestTrace> {
        let traces = self.inner.traces.lock().await;
        traces.iter().take(limit).cloned().collect()
    }

    fn info(&self) -> DevInfo {
        DevInfo {
            service: self.inner.manifest.project.name.clone(),
            rume_version: self.inner.manifest.rume_version.clone(),
            environment: self.inner.environment.clone(),
            role: self.inner.role.as_str(),
            build: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            pid: std::process::id(),
            uptime_secs: self
                .clock
                .monotonic_now()
                .saturating_duration_since(self.started)
                .as_secs(),
            availability: format!("{:?}", self.inner.availability.state()).to_ascii_lowercase(),
            lifecycle: format!("{:?}", self.inner.lifecycle.state()).to_ascii_lowercase(),
        }
    }
}

#[derive(Debug, Serialize)]
struct DevInfo {
    service: String,
    rume_version: String,
    environment: String,
    role: &'static str,
    build: &'static str,
    pid: u32,
    uptime_secs: u64,
    availability: String,
    lifecycle: String,
}

#[derive(Debug, Serialize)]
struct DevIndex {
    path: String,
    endpoints: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct DevHealth {
    availability: String,
    lifecycle: String,
    report: HealthReport,
}

#[derive(Debug, Deserialize)]
struct TraceQuery {
    limit: Option<usize>,
}

#[derive(Clone)]
struct DevAuth {
    token: SecretString,
}

impl std::fmt::Debug for DevAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DevAuth(<redacted>)")
    }
}

impl DevAuth {
    fn authorized(&self, headers: &HeaderMap) -> bool {
        if headers.get_all(AUTHORIZATION).iter().count() > 1 {
            return false;
        }
        let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        let Some((scheme, token)) = value.split_once(' ') else {
            return false;
        };
        scheme.eq_ignore_ascii_case("bearer")
            && safe_equal(token.as_bytes(), self.token.expose_secret().as_bytes())
    }
}

/// Builds the authenticated dev router for `environment`.
///
/// The caller supplies the application's configured environment; this function
/// never reads the process environment.
pub fn router<S>(
    config: DevConfig,
    state: DevState,
    environment: &Environment,
) -> Result<Router<S>, DevConfigError>
where
    S: Clone + Send + Sync + 'static,
{
    config.validate(environment)?;

    let base = config.path.trim_end_matches('/').to_string();
    let path = |suffix: &str| {
        if suffix.is_empty() {
            base.clone()
        } else {
            format!("{base}{suffix}")
        }
    };

    let auth = DevAuth {
        token: config.token.clone(),
    };

    Ok(Router::new()
        .route(&base, get(index))
        .route(&path("/manifest"), get(manifest))
        .route(&path("/info"), get(info))
        .route(&path("/health"), get(health))
        .route(&path("/traces"), get(traces))
        .route(&path("/probes"), get(probes_index))
        .route(&path("/probes/{name}"), get(probe))
        .layer(Extension(state))
        .layer(axum::middleware::from_fn_with_state(auth, require_auth)))
}

/// Records one request trace for every non-dev request.
///
/// Mount with [`axum::middleware::from_fn_with_state`] on the application
/// router when dev instrumentation is enabled.
pub async fn record_request(
    State(state): State<DevState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    // Why: enforce a path-segment boundary so a dev mount at `/_dev` does not
    // swallow an application route like `/_devices`.
    let dev_base = state.path().trim_end_matches('/');
    if path == dev_base || path.starts_with(&format!("{dev_base}/")) {
        return next.run(request).await;
    }

    let method = request.method().to_string();
    let request_id = request
        .extensions()
        .get::<rume_foundation::telemetry::RequestId>()
        .map(|id| id.as_str().to_string());
    let trace_id =
        rume_observability::TraceContext::current().map(|context| context.trace_id().to_string());
    let started = state.clock.monotonic_now();

    let response = next.run(request).await;

    state
        .record(RequestTrace {
            id: 0,
            method,
            path,
            status: response.status().as_u16(),
            duration_ms: state
                .clock
                .monotonic_now()
                .saturating_duration_since(started)
                .as_millis() as u64,
            request_id,
            trace_id,
            at_unix_ms: state.clock.now().timestamp_millis(),
        })
        .await;

    response
}

async fn require_auth(
    State(auth): State<DevAuth>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if auth.authorized(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

async fn index(Extension(state): Extension<DevState>) -> impl IntoResponse {
    axum::Json(DevIndex {
        path: state.path().to_string(),
        endpoints: vec!["manifest", "info", "health", "traces"],
    })
}

async fn manifest(Extension(state): Extension<DevState>) -> impl IntoResponse {
    axum::Json(state.inner.manifest.clone())
}

async fn info(Extension(state): Extension<DevState>) -> impl IntoResponse {
    axum::Json(state.info())
}

async fn health(Extension(state): Extension<DevState>) -> impl IntoResponse {
    let report = state.inner.health_checks.run().await;
    axum::Json(DevHealth {
        availability: format!("{:?}", state.inner.availability.state()).to_ascii_lowercase(),
        lifecycle: format!("{:?}", state.inner.lifecycle.state()).to_ascii_lowercase(),
        report,
    })
}

async fn traces(
    Extension(state): Extension<DevState>,
    Query(query): Query<TraceQuery>,
) -> impl IntoResponse {
    let limit = query.limit.unwrap_or(100).min(state.inner.capacity);
    axum::Json(state.traces(limit).await)
}

/// Maximum serialized size of one probe snapshot.
pub const MAX_PROBE_BYTES: usize = 256 * 1024;

async fn probes_index(Extension(state): Extension<DevState>) -> impl IntoResponse {
    axum::Json(
        state
            .inner
            .probes
            .keys()
            .copied()
            .collect::<Vec<&'static str>>(),
    )
}

async fn probe(
    Extension(state): Extension<DevState>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    let Some(probe) = state.inner.probes.get(name.as_str()) else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({ "error": "unknown probe" })),
        )
            .into_response();
    };

    let value = probe.snapshot().await;
    let body = match serde_json::to_vec(&value) {
        Ok(body) => body,
        Err(err) => {
            tracing::error!(probe = probe.name(), error = %err, "failed to serialize dev probe");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({ "error": "failed to serialize probe" })),
            )
                .into_response();
        }
    };

    if body.len() > MAX_PROBE_BYTES {
        tracing::warn!(
            probe = probe.name(),
            bytes = body.len(),
            "dev probe snapshot exceeds the response bound"
        );
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            axum::Json(serde_json::json!({
                "error": "probe snapshot exceeds the response bound",
                "probe": probe.name(),
                "limit": MAX_PROBE_BYTES,
            })),
        )
            .into_response();
    }

    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get as route_get;
    use rume_manifest::{ManifestBuilder, ProjectInfo, RouteEntry};
    use tower::ServiceExt;

    use super::*;

    fn state() -> DevState {
        let manifest = ManifestBuilder::new(ProjectInfo::new("test-app"))
            .route(RouteEntry::new("GET", "/users").named("users.index"))
            .build()
            .expect("manifest");
        DevState::new(
            manifest,
            Availability::new(),
            Lifecycle::new(),
            HealthChecks::new(),
            DevSurfaceConfig::new(RuntimeRole::Server, DEFAULT_PATH).with_capacity(2),
            Environment::new("test"),
        )
    }

    fn app(config: DevConfig, state: DevState) -> Router<()> {
        router::<()>(config, state, &Environment::new("test")).expect("dev router")
    }

    #[test]
    fn uptime_is_measured_from_the_injected_clock() {
        let clock = std::sync::Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let state = state().with_clock(clock.clone());
        clock.advance(std::time::Duration::from_secs(7));
        assert_eq!(state.info().uptime_secs, 7);
    }

    #[derive(Debug)]
    struct TestProbe {
        name: &'static str,
        value: serde_json::Value,
    }

    impl rume_foundation::runtime::DevProbe for TestProbe {
        fn name(&self) -> &'static str {
            self.name
        }

        fn snapshot(&self) -> rume_foundation::runtime::BoxFuture<'_, serde_json::Value> {
            let value = self.value.clone();
            Box::pin(async move { value })
        }
    }

    fn state_with_probes(probes: Vec<Arc<dyn rume_foundation::runtime::DevProbe>>) -> DevState {
        let mut registry = std::collections::BTreeMap::new();
        for probe in probes {
            registry.insert(probe.name(), probe);
        }
        let manifest = ManifestBuilder::new(ProjectInfo::new("test-app"))
            .build()
            .expect("manifest");
        DevState::new(
            manifest,
            Availability::new(),
            Lifecycle::new(),
            HealthChecks::new(),
            DevSurfaceConfig::new(RuntimeRole::Server, DEFAULT_PATH).with_probes(registry),
            Environment::new("test"),
        )
    }

    #[test]
    fn validate_rejects_non_allowlisted_environments_blank_tokens_and_template_paths() {
        let config = DevConfig::at(DEFAULT_PATH).token("token");
        assert_eq!(
            config.validate(&Environment::new("staging")),
            Err(DevConfigError::Environment {
                name: "staging".to_string()
            })
        );
        assert_eq!(
            DevConfig::at(DEFAULT_PATH)
                .token("   ")
                .validate(&Environment::new("test")),
            Err(DevConfigError::MissingToken)
        );
        assert!(matches!(
            DevConfig::at("/_dev/{id}")
                .token("token")
                .validate(&Environment::new("test")),
            Err(DevConfigError::InvalidPath { .. })
        ));
        assert!(config.validate(&Environment::new("local")).is_ok());
    }

    #[tokio::test]
    async fn duplicate_authorization_headers_are_rejected() {
        let app = app(DevConfig::at(DEFAULT_PATH).token("dev-token"), state());
        let request = Request::builder()
            .uri(DEFAULT_PATH)
            .header(AUTHORIZATION, "Bearer dev-token")
            .header(AUTHORIZATION, "Bearer dev-token")
            .body(Body::empty())
            .expect("request");
        let response = app.oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn record_request_uses_a_path_segment_boundary() {
        let state = DevState::new(
            ManifestBuilder::new(ProjectInfo::new("test-app"))
                .build()
                .expect("manifest"),
            Availability::new(),
            Lifecycle::new(),
            HealthChecks::new(),
            DevSurfaceConfig::new(RuntimeRole::Server, "/_dev"),
            Environment::new("test"),
        );
        let app: Router<()> = Router::new()
            .route("/_devices", route_get(|| async { "app" }))
            .route("/_dev/traces", route_get(|| async { "dev" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                record_request,
            ));

        for uri in ["/_devices", "/_dev/traces"] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK);
        }

        let traces = state.traces(10).await;
        assert!(
            traces.iter().any(|trace| trace.path == "/_devices"),
            "a sibling prefix must be recorded: {traces:?}"
        );
        assert!(
            !traces.iter().any(|trace| trace.path.starts_with("/_dev/")),
            "the dev surface itself must not be recorded: {traces:?}"
        );
    }

    fn authorized(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(AUTHORIZATION, "Bearer dev-token")
            .body(Body::empty())
            .expect("request")
    }

    fn environment(name: &str) -> Environment {
        Environment::new(name)
    }

    #[test]
    fn config_fails_closed() {
        assert_eq!(
            DevConfig::at("/_rume/dev").validate(&environment("development")),
            Err(DevConfigError::MissingToken)
        );
        assert_eq!(
            DevConfig::at("/_rume/dev")
                .token("t")
                .validate(&environment("production")),
            Err(DevConfigError::Production)
        );
        for path in ["dev", "/", "/a/../b", "/a:b"] {
            assert!(matches!(
                DevConfig::at(path)
                    .token("t")
                    .validate(&environment("development")),
                Err(DevConfigError::InvalidPath { .. })
            ));
        }
    }

    #[tokio::test]
    async fn rejects_missing_and_wrong_tokens() {
        let app = app(DevConfig::at(DEFAULT_PATH).token("dev-token"), state());
        for request in [
            Request::builder()
                .uri("/_rume/dev/info")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/_rume/dev/info")
                .header(AUTHORIZATION, "Bearer nope")
                .body(Body::empty())
                .unwrap(),
        ] {
            let response = app.clone().oneshot(request).await.expect("response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn serves_manifest_info_health_and_traces() {
        let state = state();
        let app = app(
            DevConfig::at(DEFAULT_PATH).token("dev-token"),
            state.clone(),
        );

        for path in [
            "/_rume/dev",
            "/_rume/dev/manifest",
            "/_rume/dev/info",
            "/_rume/dev/health",
            "/_rume/dev/traces",
        ] {
            let response = app
                .clone()
                .oneshot(authorized(path))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
    }

    #[tokio::test]
    async fn serves_registered_probes_and_rejects_unknown_names() {
        let state = state_with_probes(vec![Arc::new(TestProbe {
            name: "demo",
            value: serde_json::json!({ "ok": true }),
        })]);
        let app = app(DevConfig::at(DEFAULT_PATH).token("dev-token"), state);

        let response = app
            .clone()
            .oneshot(authorized("/_rume/dev/probes"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(String::from_utf8_lossy(&body), r#"["demo"]"#);

        let response = app
            .clone()
            .oneshot(authorized("/_rume/dev/probes/demo"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        assert_eq!(String::from_utf8_lossy(&body), r#"{"ok":true}"#);

        let response = app
            .oneshot(authorized("/_rume/dev/probes/missing"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn trace_ring_is_bounded_and_newest_first() {
        let state = state();
        for i in 0..5 {
            state
                .record(RequestTrace {
                    id: 0,
                    method: "GET".to_string(),
                    path: format!("/{i}"),
                    status: 200,
                    duration_ms: 1,
                    request_id: None,
                    trace_id: None,
                    at_unix_ms: i,
                })
                .await;
        }

        let traces = state.traces(10).await;
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0].path, "/4");
        assert_eq!(traces[1].path, "/3");
    }

    #[tokio::test]
    async fn recorder_captures_app_requests_and_skips_dev_requests() {
        let state = state();
        let app: Router<()> = Router::new()
            .route("/hello", route_get(|| async { "hi" }))
            .route("/_rume/dev/health", route_get(|| async { "dev" }))
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                record_request,
            ));

        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/hello")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("response");
        app.oneshot(
            Request::builder()
                .uri("/_rume/dev/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("response");

        let traces = state.traces(10).await;
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].path, "/hello");
        assert_eq!(traces[0].status, 200);
    }
}
