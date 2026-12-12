//! Protected operational surface (`/_ops`) for runtime inspection.
//!
//! The ops router is opt-in, authenticated, and read-only in this iteration.
//! It is mounted outside user middleware so tenant/auth layers cannot
//! accidentally make it unreachable, but inside the framework transport layers
//! so request IDs, tracing, panic catching, and body limits still apply.
//!
//! # Fail closed
//!
//! [`OpsConfig`] without [`OpsConfig::auth`] is a build error. Loopback is not
//! authentication. Tokens are compared in constant time and never formatted in
//! `Debug` output.
//!
//! # Example
//!
//! ```no_run
//! # fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use rume_ops::ops::{OpsAuth, OpsConfig};
//!
//! let config = OpsConfig::at("/_ops")
//!     .auth(OpsAuth::bearer(std::env::var("OPS_TOKEN")?));
//! # let _ = config;
//! # Ok(())
//! # }
//! ```

use rume_foundation::time::MonotonicInstant;
use std::collections::BTreeSet;

use axum::Extension;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rume_foundation::error::{ExposeSecret, SecretString};
use rume_foundation::health::{HealthChecks, HealthReport};
use rume_foundation::state::{Availability, Environment, Lifecycle};
use rume_foundation::util::safe_equal;
use rume_manifest::Manifest;
use serde::Serialize;

/// A capability the ops surface may expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OpsCapability {
    /// Liveness, availability, lifecycle, and registered health checks.
    Health,
    /// Build, version, uptime, and process information.
    Info,
    /// Module DAG from the manifest.
    Modules,
    /// Route registry from the manifest.
    Routes,
    /// Redacted configuration keys and provenance.
    Config,
}

impl OpsCapability {
    /// Stable path segment and JSON name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Info => "info",
            Self::Modules => "modules",
            Self::Routes => "routes",
            Self::Config => "config",
        }
    }
}

/// Authorizes an ops request from its headers.
pub trait OpsAuthorizer: Send + Sync + 'static {
    /// Returns `true` only when the request is authorized.
    fn authorize(&self, headers: &HeaderMap) -> bool;
}

/// Authentication strategy for the ops surface.
#[derive(Clone)]
pub struct OpsAuth {
    source: OpsAuthSource,
}

#[derive(Clone)]
enum OpsAuthSource {
    Bearer(OpsToken),
    Custom(std::sync::Arc<dyn OpsAuthorizer>),
}

/// Ops bearer token that redacts itself in `Debug`.
///
/// `SecretString` zeroizes the backing allocation on drop and never exposes the
/// value through `Debug` or `Display`.
#[derive(Clone, Debug)]
struct OpsToken(rume_foundation::util::Redacted<SecretString>);

impl OpsToken {
    fn new(token: impl Into<String>) -> Self {
        Self(rume_foundation::util::Redacted::new(SecretString::from(
            token.into(),
        )))
    }

    fn as_bytes(&self) -> &[u8] {
        self.0.expose_secret().expose_secret().as_bytes()
    }
}

impl std::fmt::Debug for OpsAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            OpsAuthSource::Bearer(_) => f.write_str("OpsAuth::Bearer(<redacted>)"),
            OpsAuthSource::Custom(_) => f.write_str("OpsAuth::Custom(<authorizer>)"),
        }
    }
}

impl OpsAuth {
    /// Requires `Authorization: Bearer <token>`.
    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            source: OpsAuthSource::Bearer(OpsToken::new(token)),
        }
    }

    /// Delegates to a custom authorizer.
    pub fn custom(authorizer: impl OpsAuthorizer) -> Self {
        Self {
            source: OpsAuthSource::Custom(std::sync::Arc::new(authorizer)),
        }
    }

    fn authorize(&self, headers: &HeaderMap) -> bool {
        // Why: multiple Authorization headers are ambiguous; a proxy could
        // smuggle a second value past a single-value check.
        if headers.get_all(AUTHORIZATION).iter().count() > 1 {
            return false;
        }
        match &self.source {
            OpsAuthSource::Bearer(expected) => {
                let Some(value) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
                    return false;
                };
                let Some((scheme, token)) = value.split_once(' ') else {
                    return false;
                };
                scheme.eq_ignore_ascii_case("bearer")
                    && safe_equal(token.as_bytes(), expected.as_bytes())
            }
            OpsAuthSource::Custom(authorizer) => authorizer.authorize(headers),
        }
    }
}

/// Configuration for the protected ops surface.
#[derive(Debug, Clone)]
pub struct OpsConfig {
    path: String,
    auth: Option<OpsAuth>,
    capabilities: BTreeSet<OpsCapability>,
}

impl OpsConfig {
    /// Creates a config at `path` exposing the read-only inspection capabilities.
    ///
    /// Authentication must be supplied with [`Self::auth`] or the application
    /// fails to build.
    pub fn at(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            auth: None,
            capabilities: [
                OpsCapability::Health,
                OpsCapability::Info,
                OpsCapability::Modules,
                OpsCapability::Routes,
                OpsCapability::Config,
            ]
            .into_iter()
            .collect(),
        }
    }

    /// Sets the authentication strategy.
    pub fn auth(mut self, auth: OpsAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Replaces the exposed capabilities.
    pub fn allow(mut self, capabilities: impl IntoIterator<Item = OpsCapability>) -> Self {
        self.capabilities = capabilities.into_iter().collect();
        self
    }

    /// Keeps the surface read-only. Mutating capabilities are not implemented yet.
    pub fn read_only(self) -> Self {
        self
    }

    /// Configured base path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Exposed capabilities.
    pub fn capabilities(&self) -> &BTreeSet<OpsCapability> {
        &self.capabilities
    }

    /// Validates the path and requires authentication.
    pub fn validate(&self) -> Result<(), OpsConfigError> {
        match &self.auth {
            None => return Err(OpsConfigError::MissingAuth),
            Some(OpsAuth {
                source: OpsAuthSource::Bearer(token),
            }) if token.as_bytes().iter().all(u8::is_ascii_whitespace) => {
                // Why: an empty bearer token would accept `Authorization: Bearer `
                // from anyone.
                return Err(OpsConfigError::EmptyBearerToken);
            }
            Some(_) => {}
        }
        if rume_http::routing::normalize_mount_path(&self.path).is_err() {
            return Err(OpsConfigError::InvalidPath {
                path: self.path.clone(),
            });
        }
        Ok(())
    }
}

/// Errors returned while configuring or building the ops surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpsConfigError {
    /// Authentication was not configured.
    MissingAuth,
    /// A bearer token was configured but is empty or whitespace-only.
    EmptyBearerToken,
    /// The base path is invalid.
    InvalidPath {
        /// Offending path.
        path: String,
    },
}

impl std::fmt::Display for OpsConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingAuth => f.write_str(
                "ops surface requires authentication: call OpsConfig::auth(...) or remove .ops(...)",
            ),
            Self::EmptyBearerToken => f.write_str(
                "ops bearer token must not be empty or whitespace-only",
            ),
            Self::InvalidPath { path } => write!(
                f,
                "invalid ops path '{path}': must start with '/', be non-root, and contain no '..' or ':'"
            ),
        }
    }
}

impl std::error::Error for OpsConfigError {}

/// Snapshot of application metadata served by the ops surface.
#[derive(Debug, Clone)]
pub struct OpsState {
    manifest: Manifest,
    availability: Availability,
    lifecycle: Lifecycle,
    health_checks: HealthChecks,
    started: MonotonicInstant,
    environment: String,
    path: String,
    capabilities: Vec<&'static str>,
    clock: std::sync::Arc<dyn rume_foundation::time::Clock>,
}

impl OpsState {
    /// Creates an ops snapshot.
    pub fn new(
        manifest: Manifest,
        availability: Availability,
        lifecycle: Lifecycle,
        health_checks: HealthChecks,
        environment: Environment,
    ) -> Self {
        let clock: std::sync::Arc<dyn rume_foundation::time::Clock> =
            std::sync::Arc::new(rume_foundation::time::SystemClock);
        Self {
            manifest,
            availability,
            lifecycle,
            health_checks,
            started: clock.monotonic_now(),
            environment: environment.name().to_string(),
            path: String::new(),
            capabilities: Vec::new(),
            clock,
        }
    }

    /// Uses `clock` for the process start instant and uptime.
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.started = clock.monotonic_now();
        self.clock = clock;
        self
    }

    /// Records the mounted path and enabled capabilities for the index route.
    pub fn with_surface(
        mut self,
        path: impl Into<String>,
        capabilities: impl IntoIterator<Item = OpsCapability>,
    ) -> Self {
        self.path = path.into();
        self.capabilities = capabilities
            .into_iter()
            .map(OpsCapability::as_str)
            .collect();
        self
    }

    fn availability_name(&self) -> String {
        format!("{:?}", self.availability.state()).to_ascii_lowercase()
    }

    fn lifecycle_name(&self) -> String {
        format!("{:?}", self.lifecycle.state()).to_ascii_lowercase()
    }

    fn info(&self) -> OpsInfo {
        OpsInfo {
            service: self.manifest.project.name.clone(),
            rume_version: self.manifest.rume_version.clone(),
            environment: self.environment.clone(),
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
            availability: self.availability_name(),
            lifecycle: self.lifecycle_name(),
        }
    }
}

#[derive(Debug, Serialize)]
struct OpsInfo {
    service: String,
    rume_version: String,
    environment: String,
    build: &'static str,
    pid: u32,
    uptime_secs: u64,
    availability: String,
    lifecycle: String,
}

#[derive(Debug, Serialize)]
struct OpsIndex {
    path: String,
    capabilities: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct OpsHealth {
    availability: String,
    lifecycle: String,
    report: HealthReport,
}

/// Builds the authenticated ops router.
///
/// Returns an error when the config is invalid (missing auth or a bad path).
pub fn router<S>(config: OpsConfig, state: OpsState) -> Result<Router<S>, OpsConfigError>
where
    S: Clone + Send + Sync + 'static,
{
    config.validate()?;

    // Why: destructure the validated config so `auth` is proven present by
    // `validate` (and still checked here) instead of `.expect()`-ing it.
    let OpsConfig {
        path,
        auth,
        capabilities,
    } = config;
    let auth = auth.ok_or(OpsConfigError::MissingAuth)?;
    let base = path.trim_end_matches('/').to_string();
    let route_path = |suffix: &str| {
        if suffix.is_empty() {
            base.clone()
        } else {
            format!("{base}{suffix}")
        }
    };

    let mut routes: Router<S> = Router::new().route(&base, get(index));

    if capabilities.contains(&OpsCapability::Health) {
        routes = routes.route(&route_path("/health"), get(health));
    }
    if capabilities.contains(&OpsCapability::Info) {
        routes = routes.route(&route_path("/info"), get(info));
    }
    if capabilities.contains(&OpsCapability::Modules) {
        routes = routes.route(&route_path("/modules"), get(modules));
    }
    if capabilities.contains(&OpsCapability::Routes) {
        routes = routes.route(&route_path("/routes"), get(routes_handler));
    }
    if capabilities.contains(&OpsCapability::Config) {
        routes = routes.route(&route_path("/config"), get(config_handler));
    }

    let capabilities = capabilities.iter().copied().collect::<Vec<_>>();
    let state = state.with_surface(base.clone(), capabilities);
    Ok(routes
        .layer(Extension(state))
        .layer(axum::middleware::from_fn_with_state(auth, require_auth)))
}

async fn require_auth(
    State(auth): State<OpsAuth>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if auth.authorize(request.headers()) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    }
}

async fn index(Extension(state): Extension<OpsState>) -> impl IntoResponse {
    axum::Json(OpsIndex {
        path: state.path,
        capabilities: state.capabilities,
    })
}

async fn health(Extension(state): Extension<OpsState>) -> impl IntoResponse {
    let report = state.health_checks.run().await;
    axum::Json(OpsHealth {
        availability: state.availability_name(),
        lifecycle: state.lifecycle_name(),
        report,
    })
}

async fn info(Extension(state): Extension<OpsState>) -> impl IntoResponse {
    axum::Json(state.info())
}

async fn modules(Extension(state): Extension<OpsState>) -> impl IntoResponse {
    axum::Json(state.manifest.modules.clone())
}

async fn routes_handler(Extension(state): Extension<OpsState>) -> impl IntoResponse {
    axum::Json(state.manifest.routes.clone())
}

async fn config_handler(Extension(state): Extension<OpsState>) -> impl IntoResponse {
    axum::Json(state.manifest.config.clone())
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use rume_manifest::{ConfigEntry, ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry};
    use tower::ServiceExt;

    use super::*;

    fn state() -> OpsState {
        let manifest = ManifestBuilder::new(ProjectInfo::new("test-app"))
            .module(ModuleEntry::new("users"))
            .route(RouteEntry::new("GET", "/users").named("users.index"))
            .config(ConfigEntry::new("DATABASE_URL").detect_secret())
            .build()
            .expect("manifest");

        OpsState::new(
            manifest,
            Availability::new(),
            Lifecycle::new(),
            HealthChecks::new(),
            Environment::new("test"),
        )
    }

    fn app(config: OpsConfig) -> Router<()> {
        router::<()>(config, state()).expect("ops router")
    }

    #[test]
    fn uptime_is_measured_from_the_injected_clock() {
        let clock = std::sync::Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let state = state().with_clock(clock.clone());
        clock.advance(std::time::Duration::from_secs(42));
        assert_eq!(state.info().uptime_secs, 42);
    }

    fn authorized(uri: &str) -> Request<Body> {
        Request::builder()
            .uri(uri)
            .header(AUTHORIZATION, "Bearer secret-token")
            .body(Body::empty())
            .expect("request")
    }

    #[test]
    fn bearer_token_is_redacted_in_debug() {
        let auth = OpsAuth::bearer("super-secret-ops-token");
        let rendered = format!("{auth:?}");
        assert_eq!(rendered, "OpsAuth::Bearer(<redacted>)");
        assert!(!rendered.contains("super-secret-ops-token"));

        let token = OpsToken::new("another-secret");
        assert_eq!(format!("{token:?}"), "OpsToken(Redacted([REDACTED]))");
        assert_eq!(token.as_bytes(), b"another-secret");
    }

    #[test]
    fn missing_auth_fails_closed() {
        let err = router::<()>(OpsConfig::at("/_ops"), state()).expect_err("must fail");
        assert_eq!(err, OpsConfigError::MissingAuth);
    }

    #[test]
    fn empty_bearer_token_fails_closed() {
        for token in ["", "   ", "\t"] {
            let err = router::<()>(OpsConfig::at("/_ops").auth(OpsAuth::bearer(token)), state())
                .expect_err("an empty bearer token must be rejected");
            assert_eq!(err, OpsConfigError::EmptyBearerToken, "{token:?}");
        }
    }

    #[test]
    fn invalid_path_is_rejected() {
        for path in ["ops", "/", "/_ops/../admin", "/_ops:x"] {
            let err = router::<()>(
                OpsConfig::at(path).auth(OpsAuth::bearer("secret-token")),
                state(),
            )
            .expect_err("must fail");
            assert!(matches!(err, OpsConfigError::InvalidPath { .. }), "{path}");
        }
    }

    #[tokio::test]
    async fn duplicate_authorization_headers_are_rejected() {
        let app = app(OpsConfig::at("/_ops").auth(OpsAuth::bearer("secret-token")));
        let request = Request::builder()
            .uri("/_ops/info")
            .header(AUTHORIZATION, "Bearer secret-token")
            .header(AUTHORIZATION, "Bearer secret-token")
            .body(Body::empty())
            .expect("request");
        let response = app.oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn rejects_missing_wrong_and_malformed_tokens() {
        let app = app(OpsConfig::at("/_ops").auth(OpsAuth::bearer("secret-token")));

        for request in [
            Request::builder()
                .uri("/_ops/info")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/_ops/info")
                .header(AUTHORIZATION, "Bearer wrong")
                .body(Body::empty())
                .unwrap(),
            Request::builder()
                .uri("/_ops/info")
                .header(AUTHORIZATION, "secret-token")
                .body(Body::empty())
                .unwrap(),
        ] {
            let response = app.clone().oneshot(request).await.expect("response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[tokio::test]
    async fn serves_enabled_capabilities_with_a_valid_token() {
        let app = app(OpsConfig::at("/_ops")
            .auth(OpsAuth::bearer("secret-token"))
            .allow([OpsCapability::Info, OpsCapability::Modules]));

        for path in ["/_ops", "/_ops/info", "/_ops/modules"] {
            let response = app
                .clone()
                .oneshot(authorized(path))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }

        for path in ["/_ops/routes", "/_ops/config", "/_ops/health"] {
            let response = app
                .clone()
                .oneshot(authorized(path))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn config_endpoint_is_redacted_and_health_runs() {
        let app = app(OpsConfig::at("/_ops").auth(OpsAuth::bearer("secret-token")));

        let config = app
            .clone()
            .oneshot(authorized("/_ops/config"))
            .await
            .expect("response");
        let body = axum::body::to_bytes(config.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = String::from_utf8(body.to_vec()).expect("utf8");
        assert!(body.contains("DATABASE_URL"));
        assert!(body.contains("\"secret\":true"));
        assert!(!body.contains("postgres://"));

        let health = app
            .oneshot(authorized("/_ops/health"))
            .await
            .expect("response");
        assert_eq!(health.status(), StatusCode::OK);
    }
}
