//! Rume application builder.
//!
//! `Rume` is a marker type for the builder API. Every Rume application carries
//! an [`AppContext`] as its Axum state.
//!
//! Submodules: `middleware` (named middleware and groups), `router` (route
//! mounting and router construction).

mod inspect;
mod middleware;
mod router;
mod run;
mod shutdown;

use axum::routing::Router;
use run::{PreparedServe, shutdown_observability_guard};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

use crate::app::builder::middleware::{AppliedStep, validate_middleware_config};
use crate::app::builder::router::{
    ModuleRouteOwners, collect_and_validate_routes, merge_module_router,
};
use crate::app::context::AppContext;
use crate::app::paths::ProjectPaths;
use crate::app::state::{ApplicationMode, AvailabilityState, LifecycleState};
use crate::package::{
    PackageBoot, PackageConfigDefault, PackageContext, PackageError, RUME_VERSION, RumePackage,
    rume_version_matches,
};
use crate::service::ServiceError;
use rume_data::persistence::migration::Migrator;
use rume_http::routing::RouteRegistry;
use rume_manifest::PackageEntry;

pub use self::middleware::MiddlewareConfigError;

/// Errors that can occur during router construction or application preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// Middleware configuration error.
    Middleware(MiddlewareConfigError),
    /// CORS configuration error.
    Cors(rume_http::transport::CorsConfigError),
    /// Module registration or dependency error.
    Module(crate::module::ModuleError),
    /// Application or module startup hook failure.
    Startup(String),
    /// Duplicate route collision across modules or application routes.
    DuplicateRoute {
        /// HTTP method.
        method: String,
        /// Route path.
        path: String,
    },
    /// Manifest assembly error.
    Manifest(String),
    /// Ops surface configuration or mounting error.
    Ops(String),
    /// Dev instrumentation configuration or mounting error.
    Dev(String),
    /// Service binding registration error.
    Service(ServiceError),
    /// Package registration, config-default, or boot error.
    Package(PackageError),
    /// Invalid process-level configuration (environment or argv).
    Config(String),
    /// Internal route registry lock was poisoned.
    RouteRegistryPoisoned,
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Middleware(err) => write!(f, "{err}"),
            Self::Cors(err) => write!(f, "{err}"),
            Self::Module(err) => write!(f, "{err}"),
            Self::Startup(msg) => write!(f, "startup failure: {msg}"),
            Self::DuplicateRoute { method, path } => {
                write!(f, "duplicate route collision for {method} {path}")
            }
            Self::Manifest(msg) => write!(f, "manifest error: {msg}"),
            Self::Ops(msg) => write!(f, "ops surface error: {msg}"),
            Self::Dev(msg) => write!(f, "dev instrumentation error: {msg}"),
            Self::Service(err) => write!(f, "{err}"),
            Self::Package(err) => write!(f, "{err}"),
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::RouteRegistryPoisoned => write!(f, "route registry lock poisoned"),
        }
    }
}

impl std::error::Error for BuildError {}

impl From<MiddlewareConfigError> for BuildError {
    fn from(err: MiddlewareConfigError) -> Self {
        Self::Middleware(err)
    }
}

impl From<rume_http::transport::CorsConfigError> for BuildError {
    fn from(err: rume_http::transport::CorsConfigError) -> Self {
        Self::Cors(err)
    }
}

impl From<crate::module::ModuleError> for BuildError {
    fn from(err: crate::module::ModuleError) -> Self {
        Self::Module(err)
    }
}

impl From<ServiceError> for BuildError {
    fn from(err: ServiceError) -> Self {
        Self::Service(err)
    }
}

impl From<PackageError> for BuildError {
    fn from(err: PackageError) -> Self {
        Self::Package(err)
    }
}

impl From<BuildError> for std::io::Error {
    fn from(err: BuildError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string())
    }
}

/// Types that can be converted into an address string for server binding.
pub trait IntoBindAddr {
    /// Converts this value into a `host:port` bind string.
    fn into_bind_string(self) -> String;
}

impl IntoBindAddr for SocketAddr {
    fn into_bind_string(self) -> String {
        self.to_string()
    }
}

impl IntoBindAddr for &str {
    fn into_bind_string(self) -> String {
        self.to_string()
    }
}

impl IntoBindAddr for String {
    fn into_bind_string(self) -> String {
        self
    }
}

impl IntoBindAddr for (&str, u16) {
    fn into_bind_string(self) -> String {
        if self.0.contains(':') && !(self.0.starts_with('[') && self.0.ends_with(']')) {
            format!("[{}]:{}", self.0, self.1)
        } else {
            format!("{}:{}", self.0, self.1)
        }
    }
}

impl IntoBindAddr for (std::net::IpAddr, u16) {
    fn into_bind_string(self) -> String {
        SocketAddr::new(self.0, self.1).to_string()
    }
}

impl IntoBindAddr for (std::net::Ipv4Addr, u16) {
    fn into_bind_string(self) -> String {
        SocketAddr::new(self.0.into(), self.1).to_string()
    }
}

impl IntoBindAddr for (std::net::Ipv6Addr, u16) {
    fn into_bind_string(self) -> String {
        SocketAddr::new(self.0.into(), self.1).to_string()
    }
}

impl IntoBindAddr for ([u8; 4], u16) {
    fn into_bind_string(self) -> String {
        SocketAddr::new(std::net::Ipv4Addr::from(self.0).into(), self.1).to_string()
    }
}

/// Trait for return types of `on_ready` startup hooks.
///
/// Implemented for `()` (infallible hooks) and `Result<(), E>` (fallible hooks).
pub trait IntoHookResult: Send {
    /// Converts the hook return value into the shared result type.
    fn into_hook_result(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

impl IntoHookResult for () {
    fn into_hook_result(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
}

impl<E> IntoHookResult for Result<(), E>
where
    E: Into<Box<dyn std::error::Error + Send + Sync>> + Send,
{
    fn into_hook_result(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.map_err(Into::into)
    }
}

/// Process-level configuration read from environment variables and argv.
///
/// Parsed once at the run boundary so `RumeBuilder::new` never reads ambient
/// process state. Explicit builder setters always win over these values.
#[derive(Debug, Clone, Default)]
pub struct ProcessOverrides {
    role: Option<rume_foundation::runtime::RuntimeRole>,
    /// Raw invalid role value, kept so the run boundary fails closed instead
    /// of silently falling back to `RuntimeRole::All`.
    role_error: Option<String>,
    mode: Option<ApplicationMode>,
    task_name: Option<String>,
    task_list: bool,
    #[cfg(feature = "dev")]
    dev: Option<crate::app::dev::DevConfig>,
    environment: Option<rume_foundation::state::Environment>,
    inspect_target: Option<inspect::InspectTarget>,
}

impl ProcessOverrides {
    /// Reads the process environment and argv.
    pub fn from_env_and_args() -> Self {
        let args: Vec<String> = std::env::args_os()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let mut overrides = Self::parse(
            |key| std::env::var(key).ok(),
            &args,
            #[cfg(feature = "dev")]
            crate::app::dev::DevConfig::from_env(),
            #[cfg(not(feature = "dev"))]
            None,
        );
        // Why: resolve the environment once at the process boundary using the
        // fail-closed rule, so response rendering never reads process env.
        overrides.environment = Some(rume_foundation::error::fail_closed_environment());
        overrides
    }

    fn parse(
        env: impl Fn(&str) -> Option<String>,
        args: &[String],
        #[cfg(feature = "dev")] dev: Option<crate::app::dev::DevConfig>,
        #[cfg(not(feature = "dev"))] _dev: Option<()>,
    ) -> Self {
        let has_arg = |name: &str| args.iter().any(|arg| arg == name);

        let inspect = env("RUME_INSPECT").filter(|value| !value.is_empty());
        let mode = if inspect.as_deref() == Some("openapi") || has_arg("--rume-inspect-openapi") {
            Some(ApplicationMode::OpenApi)
        } else if inspect.is_some()
            || has_arg("--inspect")
            || has_arg("--rume-inspect-routes")
            || has_arg("--rume-inspect-bundle")
        {
            Some(ApplicationMode::Inspect)
        } else if env("RUME_TASK").is_some_and(|value| !value.is_empty())
            || env("RUME_TASK_LIST").is_some_and(|value| !value.is_empty())
            || args.iter().any(|arg| {
                arg == "--rume-list-tasks"
                    || arg == "--rume-task"
                    || arg.starts_with("--rume-task=")
            })
        {
            Some(ApplicationMode::Task)
        } else {
            None
        };

        let role_value = args
            .iter()
            .enumerate()
            .find_map(|(index, arg)| {
                arg.strip_prefix("--rume-role=")
                    .map(str::to_string)
                    .or_else(|| {
                        (arg == "--rume-role")
                            .then(|| args.get(index + 1).cloned())
                            .flatten()
                    })
            })
            .or_else(|| env("RUME_ROLE"));
        let (role, role_error) = match role_value {
            Some(value) => match rume_foundation::runtime::RuntimeRole::parse(&value) {
                Some(role) => (Some(role), None),
                None => (None, Some(value)),
            },
            None => (None, None),
        };

        let task_name = args
            .iter()
            .enumerate()
            .find_map(|(index, arg)| {
                if arg == "--rume-task" {
                    args.get(index + 1)
                        .cloned()
                        .filter(|value| !value.is_empty())
                } else {
                    None
                }
            })
            .or_else(|| {
                args.iter().find_map(|arg| {
                    arg.strip_prefix("--rume-task=")
                        .map(str::to_string)
                        .filter(|value| !value.is_empty())
                })
            })
            .or_else(|| env("RUME_TASK").filter(|value| !value.is_empty()));

        let task_list = env("RUME_TASK_LIST").is_some_and(|value| !value.is_empty())
            || has_arg("--rume-list-tasks");
        let inspect_target = inspect::parse_target(&env, args);

        Self {
            role,
            role_error,
            mode,
            task_name,
            task_list,
            #[cfg(feature = "dev")]
            dev,
            environment: None,
            inspect_target,
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        #[cfg(feature = "dev")]
        let dev_empty = self.dev.is_none();
        #[cfg(not(feature = "dev"))]
        let dev_empty = true;
        self.role.is_none()
            && self.role_error.is_none()
            && self.mode.is_none()
            && self.task_name.is_none()
            && !self.task_list
            && dev_empty
            && self.environment.is_none()
            && self.inspect_target.is_none()
    }
}

/// A configured Rume application.
///
/// `Rume` is a marker type for the builder API. Every Rume application carries
/// an [`AppContext`] as its Axum state.
pub struct Rume<E = (), C = (), S = ()> {
    _state: std::marker::PhantomData<(E, C, S)>,
}

impl Rume<(), (), ()> {
    /// Create a new progressive Rume application with default configuration.
    ///
    /// The application starts with default paths, availability, lifecycle,
    /// health checks, and empty state `()`. Modules encapsulate their own private
    /// state via `.with_state()` on their sub-routers. Applications requiring custom
    /// typed global state in [`AppContext`] must initialize via [`AppContext::builder`]
    /// and [`Rume::builder`].
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> RumeBuilder<(), (), ()> {
        let paths = ProjectPaths::from_current_dir();
        let availability = crate::app::state::Availability::new();
        let health_checks = rume_http::routing::HealthChecks::new();
        let ctx = AppContext::new((), (), paths, availability, health_checks, ());
        RumeBuilder::new(ctx)
    }
}

impl<E, C, S> Rume<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    /// Create a builder initialized with an [`AppContext`] as Axum state.
    ///
    /// This is the entry point for fully configured applications carrying
    /// custom environment, configuration, and state.
    pub fn builder(ctx: AppContext<E, C, S>) -> RumeBuilder<E, C, S> {
        RumeBuilder::new(ctx)
    }
}

/// Type alias for an application `on_ready` startup hook.
///
/// Exposed for `rume-testing`'s `RumeTestingExt` lifecycle runner.
pub type ReadyHook<E, C, S> = Box<
    dyn FnOnce(
            AppContext<E, C, S>,
        ) -> Pin<
            Box<dyn Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>> + Send>,
        > + Send,
>;

/// Type alias for an application `on_shutdown` teardown hook.
///
/// Exposed for `rume-testing`'s `RumeTestingExt` lifecycle runner.
pub type ShutdownHook<E, C, S> =
    Box<dyn FnOnce(AppContext<E, C, S>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// Decomposed parts of a [`RumeBuilder`] needed to construct and manage a test application.
///
/// Exists to support `rume-testing`'s `RumeTestingExt` without creating a circular dependency
/// between `rume-app` and `rume-testing`.
pub struct TestAppParts<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    /// Application context.
    pub ctx: AppContext<E, C, S>,
    /// Router with state applied.
    pub router: axum::Router<()>,
    /// Registered modules.
    pub modules: Vec<Arc<dyn crate::module::Module>>,
    /// Modules resolved into dependency order.
    pub resolved_modules: crate::app::lifecycle::ResolvedModules,
    /// Startup mode.
    pub mode: ApplicationMode,
    /// Registered ready hooks.
    pub on_ready: Vec<ReadyHook<E, C, S>>,
    /// Registered shutdown hooks.
    pub on_shutdown: Vec<ShutdownHook<E, C, S>>,
    /// Graceful shutdown timeout.
    pub shutdown_timeout: Duration,
}

/// Embedded package assets mounted under `/vendor/<namespace>`.
#[cfg(feature = "static-embed")]
pub(crate) struct PackageAssetMount<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    pub(crate) package: String,
    pub(crate) namespace: String,
    pub(crate) router: Router<AppContext<E, C, S>>,
}

/// HTTP transport and response configuration.
struct TransportConfig {
    bind: String,
    body_limit: Option<usize>,
    cors: Option<rume_http::transport::CorsConfig>,
    compression: Option<rume_http::transport::CompressionConfig>,
    redaction: Option<rume_observability::RedactionConfig>,
    #[cfg(feature = "tls")]
    tls: Option<rume_http::tls::TlsConfig>,
}

/// Named middleware, groups, and the declaration-ordered pipeline.
#[allow(clippy::type_complexity)]
struct MiddlewarePipeline<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    middleware: BTreeMap<
        String,
        Box<
            dyn Fn(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>>
                + Send
                + Sync
                + 'static,
        >,
    >,
    middleware_order: Vec<AppliedStep>,
    groups: BTreeMap<String, Vec<String>>,
    groups_order: Vec<String>,
    applied_middleware: BTreeSet<String>,
    applied_groups: BTreeSet<String>,
    layers: Vec<
        Box<
            dyn FnOnce(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>>
                + Send
                + Sync
                + 'static,
        >,
    >,
    #[cfg(feature = "http-cache")]
    http_cache: Option<rume_http::http_cache::HttpCacheLayer>,
}

/// Installed packages, their hooks/assets, and deferred registration errors.
struct PackageState<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    packages: Vec<PackageEntry>,
    package_boots: Vec<(String, &'static str, PackageBoot)>,
    package_migrations: rume_data::persistence::migration::MigrationRegistry,
    #[cfg(feature = "static-embed")]
    package_assets: Vec<PackageAssetMount<E, C, S>>,
    config_defaults: Vec<PackageConfigDefault>,
    service_error: Option<ServiceError>,
    package_error: Option<PackageError>,
    _state: StateMarker<E, C, S>,
}

/// Keeps the generic parameters of [`PackageState`] constrained without
/// storing any value of them (invariant in `E`, `C`, and `S`).
type StateMarker<E, C, S> = std::marker::PhantomData<fn() -> (E, C, S)>;

/// Optional operational, development, realtime, and OpenAPI surfaces.
struct SurfaceConfig {
    #[cfg(feature = "ops")]
    ops: Option<crate::app::ops::OpsConfig>,
    #[cfg(feature = "dev")]
    dev: Option<crate::app::dev::DevConfig>,
    #[cfg(feature = "dev")]
    dev_probes: Vec<Arc<dyn rume_foundation::runtime::DevProbe>>,
    #[cfg(feature = "realtime")]
    realtime: Option<rume_realtime::realtime::RealtimeHub>,
    openapi_info: Option<rume_http::openapi::OpenApiInfo>,
}

/// Runtime role, lifecycle hooks, shutdown budget, tasks, and process inputs.
struct RuntimeConfig<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    runtime_services: Vec<Arc<dyn rume_foundation::runtime::RuntimeService>>,
    role: Option<rume_foundation::runtime::RuntimeRole>,
    mode: ApplicationMode,
    on_ready: Vec<ReadyHook<E, C, S>>,
    on_shutdown: Vec<ShutdownHook<E, C, S>>,
    shutdown_timeout: Duration,
    shutdown_pre_drain_delay: Duration,
    observability_guard: Option<rume_observability::ObservabilityGuard>,
    tasks: crate::app::task::TaskRegistry<E, C, S>,
    task_name: Option<String>,
    task_error: Option<crate::app::task::TaskError>,
    process: Option<ProcessOverrides>,
    environment: Option<rume_foundation::state::Environment>,
}

/// Builder for a [`Rume`] application.
pub struct RumeBuilder<E, C, S = ()>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    ctx: AppContext<E, C, S>,
    router: Router<AppContext<E, C, S>>,
    /// Application-scoped route registry. Cloned from the [`AppContext`] at
    /// construction; [`run`](Self::run) passes it back into the context.
    route_registry: Arc<std::sync::RwLock<RouteRegistry>>,
    /// Registered first-class application modules.
    modules: Vec<Arc<dyn crate::module::Module>>,
    transport: TransportConfig,
    middleware_pipeline: MiddlewarePipeline<E, C, S>,
    package_state: PackageState<E, C, S>,
    surface: SurfaceConfig,
    runtime: RuntimeConfig<E, C, S>,
    manifest_extras: inspect::ManifestExtras,
}

impl<E, C, S> RumeBuilder<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    pub(crate) fn new(ctx: AppContext<E, C, S>) -> Self {
        let route_registry = Arc::new(std::sync::RwLock::new((*ctx.route_registry).clone()));
        Self {
            ctx,
            router: Router::new(),
            route_registry,
            modules: Vec::new(),
            transport: TransportConfig {
                bind: "127.0.0.1:3000".to_string(),
                body_limit: Some(rume_http::transport::DEFAULT_BODY_LIMIT_BYTES),
                cors: None,
                compression: None,
                redaction: None,
                #[cfg(feature = "tls")]
                tls: None,
            },
            middleware_pipeline: MiddlewarePipeline {
                middleware: BTreeMap::new(),
                middleware_order: Vec::new(),
                groups: BTreeMap::new(),
                groups_order: Vec::new(),
                applied_middleware: BTreeSet::new(),
                applied_groups: BTreeSet::new(),
                layers: Vec::new(),
                #[cfg(feature = "http-cache")]
                http_cache: None,
            },
            package_state: PackageState {
                packages: Vec::new(),
                package_boots: Vec::new(),
                package_migrations: rume_data::persistence::migration::MigrationRegistry::new(),
                #[cfg(feature = "static-embed")]
                package_assets: Vec::new(),
                config_defaults: Vec::new(),
                service_error: None,
                package_error: None,
                _state: std::marker::PhantomData,
            },
            surface: SurfaceConfig {
                #[cfg(feature = "ops")]
                ops: None,
                // Why: process env is read at the run boundary via
                // `ProcessOverrides`, never in `new()`.
                #[cfg(feature = "dev")]
                dev: None,
                #[cfg(feature = "dev")]
                dev_probes: Vec::new(),
                #[cfg(feature = "realtime")]
                realtime: None,
                openapi_info: None,
            },
            runtime: RuntimeConfig {
                runtime_services: Vec::new(),
                role: None,
                mode: ApplicationMode::Run,
                on_ready: Vec::new(),
                on_shutdown: Vec::new(),
                shutdown_timeout: Duration::from_secs(30),
                shutdown_pre_drain_delay: Duration::ZERO,
                observability_guard: None,
                tasks: crate::app::task::TaskRegistry::new(),
                task_name: None,
                task_error: None,
                process: None,
                environment: None,
            },
            manifest_extras: inspect::ManifestExtras::default(),
        }
    }

    fn record_route(&self, info: rume_http::routing::RouteInfo) {
        self.route_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .register(info);
    }

    /// Registers one module.
    pub fn module(mut self, module: impl crate::module::Module) -> Self {
        self.push_module(module);
        self
    }

    pub(crate) fn push_module(&mut self, module: impl crate::module::Module) {
        self.modules.push(Arc::new(module));
    }

    /// Binds a typed service implementation for an object-safe API trait.
    ///
    /// Call sites resolve the binding through [`ServiceRegistry`](crate::service::ServiceRegistry)
    /// and depend only on the trait, never on the transport:
    ///
    /// ```
    /// use rume_app::app::Rume;
    /// use rume_app::service::ServiceFuture;
    /// use rume_foundation::AppError;
    /// use std::sync::Arc;
    ///
    /// trait Greeter: Send + Sync + 'static {
    ///     fn greet(&self, name: String) -> ServiceFuture<'_, Result<String, AppError>>;
    /// }
    ///
    /// struct LocalGreeter;
    /// impl Greeter for LocalGreeter {
    ///     fn greet(&self, name: String) -> ServiceFuture<'_, Result<String, AppError>> {
    ///         Box::pin(async move { Ok(format!("hello {name}")) })
    ///     }
    /// }
    ///
    /// let builder = Rume::new().bind_service::<dyn Greeter>(Arc::new(LocalGreeter));
    /// ```
    ///
    /// Duplicate bindings for the same trait fail during preflight.
    pub fn bind_service<A>(mut self, service: Arc<A>) -> Self
    where
        A: ?Sized + Send + Sync + 'static,
    {
        if let Err(err) = self.ctx.services.register(service)
            && self.package_state.service_error.is_none()
        {
            self.package_state.service_error = Some(err);
        }
        self
    }

    /// Builds and binds a service from a typed [`crate::service::ServiceConfig`].
    ///
    /// Requires the `http-client` feature.
    ///
    /// The caller's [`crate::service::ServiceFactory`] chooses the concrete
    /// implementation for the configured transport (`inproc`, `http`, or
    /// `grpc`). Parsing errors are the caller's; binding errors are deferred to
    /// preflight like [`Self::bind_service`].
    #[cfg(feature = "http-client")]
    pub fn bind_service_from_config<A, F>(
        mut self,
        config: crate::service::ServiceConfig,
        factory: F,
    ) -> Self
    where
        A: ?Sized + Send + Sync + 'static,
        F: crate::service::ServiceFactory<A>,
    {
        if let Err(err) = self
            .ctx
            .services
            .register_from_config::<A, F>(&config, factory)
            && self.package_state.service_error.is_none()
        {
            self.package_state.service_error = Some(err);
        }
        self
    }

    /// Installs a package, registering its contributions in installation order.
    ///
    /// The package's `register` hook runs immediately; its `boot` hook runs once
    /// after all packages have registered, when the router is built.
    pub fn package<P>(mut self, package: P) -> Self
    where
        P: RumePackage,
    {
        if self
            .package_state
            .packages
            .iter()
            .any(|installed| installed.name == package.name())
        {
            if self.package_state.package_error.is_none() {
                self.package_state.package_error = Some(PackageError::DuplicatePackage {
                    package: package.name().to_string(),
                });
            }
            return self;
        }
        if let Some(requirement) = package.rume_version_req() {
            match rume_version_matches(requirement, RUME_VERSION) {
                Ok(true) => {}
                Ok(false) => {
                    if self.package_state.package_error.is_none() {
                        self.package_state.package_error =
                            Some(PackageError::IncompatibleRumeVersion {
                                package: package.name().to_string(),
                                required: requirement.to_string(),
                                actual: RUME_VERSION,
                            });
                    }
                    return self;
                }
                Err(message) => {
                    if self.package_state.package_error.is_none() {
                        self.package_state.package_error =
                            Some(PackageError::InvalidRumeVersionRequirement {
                                package: package.name().to_string(),
                                requirement: requirement.to_string(),
                                message,
                            });
                    }
                    return self;
                }
            }
        }
        let mut entry = PackageEntry::new(package.name(), package.version());
        if let Some(requirement) = package.rume_version_req() {
            entry = entry.with_rume_version_req(requirement);
        }
        self.package_state.packages.push(entry);
        let registration = {
            let mut registrar =
                crate::package::PackageRegistrar::new(package.name(), package.version(), &mut self);
            package.register(&mut registrar)
        };
        if let Err(err) = registration
            && self.package_state.package_error.is_none()
        {
            self.package_state.package_error = Some(err);
        }
        self.package_state.package_boots.push((
            package.name().to_string(),
            package.version(),
            Box::new(move |ctx| package.boot(&ctx)),
        ));
        self
    }

    pub(crate) fn push_config_default(&mut self, default: PackageConfigDefault) {
        self.package_state.config_defaults.push(default);
    }

    /// Migration identifiers already contributed by installed packages.
    pub(crate) fn package_migration_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.package_state.package_migrations.ids()
    }

    /// Appends package migrations, preserving their declaration order.
    pub(crate) fn extend_package_migrations(
        &mut self,
        migrations: Migrator,
    ) -> Result<(), rume_data::persistence::migration::DuplicateMigrationId> {
        self.package_state
            .package_migrations
            .extend(migrations.migrations().iter().cloned())
    }

    /// Returns the migrations contributed by installed packages in installation order.
    ///
    /// Rume does not run migrations itself: the application merges this
    /// [`Migrator`] with its own and decides when to call `run_pending`.
    pub fn package_migrations(&self) -> Migrator {
        self.package_state
            .package_migrations
            .clone()
            .into_migrator()
    }

    /// Package that already owns `namespace`, if any.
    #[cfg(feature = "static-embed")]
    pub(crate) fn package_asset_namespace_owner(&self, namespace: &str) -> Option<&str> {
        self.package_state
            .package_assets
            .iter()
            .find(|asset| asset.namespace == namespace)
            .map(|asset| asset.package.as_str())
    }

    /// Stores an embedded asset router for mounting under `/vendor/<namespace>`.
    #[cfg(feature = "static-embed")]
    pub(crate) fn push_package_assets<A>(
        &mut self,
        package: &str,
        namespace: &str,
        config: rume_http::static_files::EmbeddedAssetsConfig,
    ) where
        A: rume_http::static_files::RustEmbed + Send + Sync + 'static,
    {
        self.package_state.package_assets.push(PackageAssetMount {
            package: package.to_string(),
            namespace: namespace.to_string(),
            router: rume_http::static_files::embedded_assets_router::<A, AppContext<E, C, S>>(
                config,
            ),
        });
    }

    pub(crate) fn health_checks_mut(&mut self) -> &mut rume_http::routing::HealthChecks {
        &mut self.ctx.health_checks
    }

    /// Access the typed service registry.
    pub fn services(&self) -> &crate::service::ServiceRegistry {
        &self.ctx.services
    }

    /// Alias for [`Self::module`].
    pub fn register_module(self, module: impl crate::module::Module) -> Self {
        self.module(module)
    }

    /// Registers a supervised long-lived runtime service.
    ///
    /// Services start in registration order after module startup hooks and
    /// drain in reverse order during graceful shutdown. Register a worker
    /// before the relay that feeds it so the relay stops before the worker
    /// drains.
    pub fn service<R>(mut self, service: R) -> Self
    where
        R: rume_foundation::runtime::RuntimeService,
    {
        self.runtime.runtime_services.push(Arc::new(service));
        self
    }

    /// Selects the runtime role for this process.
    ///
    /// Overrides `RUME_ROLE` and `--rume-role`. `All` (the default when unset)
    /// serves HTTP and runs every registered runtime service. `Server` serves
    /// HTTP only; `Worker`, `Scheduler`, and `Relay` run matching services
    /// without binding a port.
    pub fn role(mut self, role: rume_foundation::runtime::RuntimeRole) -> Self {
        self.runtime.role = Some(role);
        self
    }

    /// Supplies pre-parsed process env/argv overrides.
    ///
    /// Use this to run deterministically without reading the ambient process
    /// environment (the run boundary otherwise calls
    /// [`ProcessOverrides::from_env_and_args`] automatically).
    pub fn process_overrides(mut self, overrides: ProcessOverrides) -> Self {
        self.runtime.process = Some(overrides);
        self
    }

    /// Reads process env/argv once at the run boundary.
    ///
    /// Fails closed when a role value is present but unknown instead of
    /// silently running every role.
    fn apply_process_overrides(&mut self) -> Result<(), BuildError> {
        // Why: an explicitly supplied `ProcessOverrides` (even the default) is
        // hermetic; ambient env/argv is read only when the caller supplied none.
        if self.runtime.process.is_none() {
            self.runtime.process = Some(ProcessOverrides::from_env_and_args());
        }
        let process = self.runtime.process.as_ref().expect("process set above");
        if let Some(value) = process.role_error.clone() {
            return Err(BuildError::Config(format!(
                "unknown runtime role '{value}' (expected all, server, worker, scheduler or relay)"
            )));
        }
        #[cfg(feature = "dev")]
        if self.surface.dev.is_none() {
            self.surface.dev = process.dev.clone();
        }
        if self.runtime.environment.is_none() {
            self.runtime.environment = process.environment.clone();
        }
        Ok(())
    }

    /// Sets the environment used to render error responses.
    ///
    /// Defaults to the fail-closed production environment when unset and no
    /// environment is scoped to the request.
    pub fn environment(mut self, environment: rume_foundation::state::Environment) -> Self {
        self.runtime.environment = Some(environment);
        self
    }

    /// Resolves the effective role from the builder, `RUME_ROLE`, or `--rume-role`.
    pub fn effective_role(&self) -> rume_foundation::runtime::RuntimeRole {
        self.runtime
            .role
            .or(self
                .runtime
                .process
                .as_ref()
                .and_then(|process| process.role))
            .unwrap_or(rume_foundation::runtime::RuntimeRole::All)
    }

    /// Decomposes the builder into the parts a test application needs.
    pub fn into_test_parts(mut self) -> Result<TestAppParts<E, C, S>, BuildError> {
        self.apply_process_overrides()?;
        let modules = self.modules.clone();
        let resolved_modules = self.prepare_application(false)?;
        let on_shutdown = std::mem::take(&mut self.runtime.on_shutdown);
        let on_ready = std::mem::take(&mut self.runtime.on_ready);
        let shutdown_timeout = self.runtime.shutdown_timeout;
        let ctx = self.ctx.clone();
        let mode = self.runtime.mode;

        let (app_router, ctx) = self.build_router_with_resolved(ctx, &resolved_modules.startup)?;

        Ok(TestAppParts {
            router: app_router.with_state(ctx.clone()),
            ctx,
            modules,
            resolved_modules,
            mode,
            on_ready,
            on_shutdown,
            shutdown_timeout,
        })
    }

    /// Builds the application manifest without serving traffic, running
    /// lifecycle hooks, or connecting to a database.
    ///
    /// This is the programmatic form of `rume inspect --json`, useful for
    /// tooling and golden tests.
    pub fn build_manifest(self) -> Result<rume_manifest::Manifest, BuildError> {
        let paths = self.ctx.paths.clone();
        let all_modules = self.modules.clone();
        let packages = self.package_state.packages.clone();
        let tasks = inspect::task_entries(&self.runtime.tasks.list());
        let extras = self.manifest_extras.clone();

        let (registry, owners) = self
            .inspect_routes_preflight()
            .map_err(|err| BuildError::Manifest(err.to_string()))?;
        let modules = inspect::module_entries(&all_modules, &owners);

        inspect::assemble(
            &paths,
            &modules,
            &packages,
            &tasks,
            registry.routes(),
            &owners,
            &extras,
            &|key| std::env::var(key).ok(),
        )
        .map_err(|err| BuildError::Manifest(err.to_string()))
    }

    /// Contributes a background job to the manifest.
    pub fn manifest_job(mut self, job: rume_manifest::JobEntry) -> Self {
        self.manifest_extras.jobs.push(job);
        self
    }

    /// Contributes a domain event type to the manifest.
    pub fn manifest_event(mut self, event: rume_manifest::EventEntry) -> Self {
        self.manifest_extras.events.push(event);
        self
    }

    /// Contributes a durable workflow to the manifest.
    pub fn manifest_workflow(mut self, workflow: rume_manifest::WorkflowEntry) -> Self {
        self.manifest_extras.workflows.push(workflow);
        self
    }

    /// Contributes a realtime channel to the manifest.
    pub fn manifest_channel(mut self, channel: rume_manifest::ChannelEntry) -> Self {
        self.manifest_extras.channels.push(channel);
        self
    }

    /// Replaces the router under test together with its route registry.
    pub fn router(
        mut self,
        router: impl Into<rume_http::routing::Router<AppContext<E, C, S>>>,
    ) -> Self {
        let (axum_router, registry) = router.into().into_parts();
        self.router = axum_router;
        *self
            .route_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = registry;
        self
    }

    /// Sets the bind address.
    pub fn bind(mut self, addr: impl IntoBindAddr) -> Self {
        self.transport.bind = addr.into_bind_string();
        self
    }

    /// Sets the startup mode.
    pub fn mode(mut self, mode: ApplicationMode) -> Self {
        self.runtime.mode = mode;
        self
    }

    /// Sets the application state.
    pub fn state(mut self, state: S) -> Self {
        self.ctx.state = state;
        self
    }

    /// Sets the project directory layout.
    pub fn paths(mut self, paths: ProjectPaths) -> Self {
        self.ctx.paths = paths;
        self
    }

    /// Registers a hook that runs once the application is ready.
    pub fn on_ready<F, Fut, R>(mut self, f: F) -> Self
    where
        F: FnOnce(AppContext<E, C, S>) -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoHookResult + 'static,
    {
        self.runtime.on_ready.push(Box::new(move |ctx| {
            Box::pin(async move { f(ctx).await.into_hook_result() })
        }));
        self
    }

    /// Registers a hook that runs during graceful shutdown.
    pub fn on_shutdown<F, Fut>(mut self, f: F) -> Self
    where
        F: FnOnce(AppContext<E, C, S>) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.runtime
            .on_shutdown
            .push(Box::new(move |ctx| Box::pin(f(ctx))));
        self
    }

    /// The shared lifecycle handle.
    pub fn lifecycle(&self) -> crate::app::state::Lifecycle {
        self.ctx.lifecycle.clone()
    }

    /// The shared availability handle.
    pub fn availability(&self) -> crate::app::state::Availability {
        self.ctx.availability.clone()
    }

    /// The project directory layout.
    pub fn paths_ref(&self) -> &ProjectPaths {
        &self.ctx.paths
    }

    /// The registered health checks.
    pub fn health_checks(&self) -> rume_http::routing::HealthChecks {
        self.ctx.health_checks.clone()
    }

    /// Sets the graceful shutdown timeout.
    pub fn shutdown_timeout(mut self, duration: Duration) -> Self {
        self.runtime.shutdown_timeout = duration;
        self
    }

    /// Sets an optional delay before draining during shutdown.
    ///
    /// The delay is charged against the shutdown budget, so total shutdown
    /// still never exceeds `shutdown_timeout`.
    pub fn shutdown_pre_drain_delay(mut self, delay: Duration) -> Self {
        self.runtime.shutdown_pre_drain_delay = delay;
        self
    }

    /// Set the transport-level maximum request body size in bytes (default: 2 MiB).
    pub fn body_limit(mut self, max_bytes: usize) -> Self {
        self.transport.body_limit = Some(max_bytes);
        self
    }

    /// Disable the transport-level request body size limit.
    pub fn without_body_limit(mut self) -> Self {
        self.transport.body_limit = None;
        self
    }

    /// Enable fail-closed CORS middleware with the given [`rume_http::transport::CorsConfig`].
    pub fn cors(mut self, config: rume_http::transport::CorsConfig) -> Self {
        self.transport.cors = Some(config);
        self
    }

    /// Enable HTTP response compression (gzip, brotli, zstd) with the given [`rume_http::transport::CompressionConfig`].
    pub fn compression(mut self, config: rume_http::transport::CompressionConfig) -> Self {
        self.transport.compression = Some(config);
        self
    }

    /// Configure structured PII redaction on the framework [`ObservabilityLayer`](crate::app::observability::ObservabilityLayer).
    pub fn redaction(mut self, config: rume_observability::RedactionConfig) -> Self {
        self.transport.redaction = Some(config);
        self
    }

    /// Transfers ownership of an initialized [`rume_observability::ObservabilityGuard`].
    ///
    /// Rume only shuts down OpenTelemetry providers it owns. Passing a guard
    /// here makes this application responsible for flushing and shutting them
    /// down during graceful shutdown; without it, global observability state
    /// is left untouched.
    pub fn observability_guard(mut self, guard: rume_observability::ObservabilityGuard) -> Self {
        self.runtime.observability_guard = Some(guard);
        self
    }

    /// Enable native TLS (HTTP/1.1 + HTTP/2 ALPN, and optional ACME) with the given [`rume_http::tls::TlsConfig`].
    #[cfg(feature = "tls")]
    pub fn tls(mut self, config: rume_http::tls::TlsConfig) -> Self {
        self.transport.tls = Some(config);
        self
    }

    /// Attach a [`rume_realtime::realtime::RealtimeHub`] to application extensions and graceful shutdown.
    #[cfg(feature = "realtime")]
    pub fn realtime(mut self, hub: rume_realtime::realtime::RealtimeHub) -> Self {
        // One drain path: the hub is a normal runtime service and is also
        // mounted as an extension for handlers.
        self.runtime
            .runtime_services
            .push(Arc::new(hub.clone()) as Arc<dyn rume_foundation::runtime::RuntimeService>);
        self.surface.realtime = Some(hub);
        self
    }

    /// Mounts the protected operational surface.
    ///
    /// The surface is disabled by default. [`crate::app::ops::OpsConfig`] must
    /// configure authentication; otherwise the application fails to build.
    #[cfg(feature = "ops")]
    pub fn ops(mut self, config: crate::app::ops::OpsConfig) -> Self {
        self.surface.ops = Some(config);
        self
    }

    /// Mounts the development instrumentation surface (`/_rume/dev`).
    ///
    /// Requires a bearer token and refuses to mount in production. It records
    /// a bounded ring of request traces for the `rume dev` dashboard.
    #[cfg(feature = "dev")]
    pub fn dev(mut self, config: crate::app::dev::DevConfig) -> Self {
        self.surface.dev = Some(config);
        self
    }

    /// Registers a read-only diagnostic probe for the dev dashboard.
    ///
    /// Probe names must be unique; a duplicate fails the build.
    #[cfg(feature = "dev")]
    pub fn dev_probe(mut self, probe: impl rume_foundation::runtime::DevProbe) -> Self {
        self.surface.dev_probes.push(Arc::new(probe));
        self
    }

    /// Serve static files from disk (with optional SPA fallback) as the router fallback.
    pub fn static_files(mut self, config: rume_http::static_files::StaticFilesConfig) -> Self {
        self.router = self
            .router
            .fallback_service(rume_http::static_files::static_files_router(config));
        self
    }

    /// Serve compile-time embedded assets via `rust-embed` as the router fallback.
    #[cfg(feature = "static-embed")]
    pub fn embedded_assets<A>(
        mut self,
        config: rume_http::static_files::EmbeddedAssetsConfig,
    ) -> Self
    where
        A: rume_http::static_files::RustEmbed + Send + Sync + 'static,
    {
        self.router =
            self.router
                .fallback_service(rume_http::static_files::embedded_assets_router::<A, _>(
                    config,
                ));
        self
    }

    /// Apply an [`rume_http::http_cache::HttpCacheLayer`] strictly inside all user
    /// `.layer()` and `.middleware()` layers so tenant/auth extractors always run first.
    #[cfg(feature = "http-cache")]
    pub fn http_cache(mut self, layer: rume_http::http_cache::HttpCacheLayer) -> Self {
        self.middleware_pipeline.http_cache = Some(layer);
        self
    }

    /// Apply an anonymous HTTP response cache (tenant identity is ignored).
    ///
    /// Use only when responses cannot vary by tenant; otherwise use
    /// [`RumeBuilder::http_cache_tenant_scoped`].
    #[cfg(feature = "http-cache")]
    pub fn http_cache_anonymous(
        self,
        backend: std::sync::Arc<dyn rume_data::cache::CacheBackend>,
        config: rume_http::http_cache::HttpCacheConfig,
    ) -> Self {
        self.http_cache(rume_http::http_cache::HttpCacheLayer::anonymous(
            backend, config,
        ))
    }

    /// Apply a tenant-scoped HTTP response cache.
    ///
    /// Requests without a resolved tenant bypass the cache, and `policy`
    /// namespaces the keys of every tenant. The policy is mandatory so a
    /// tenant-aware cache can never be built tenant-agnostically.
    #[cfg(feature = "http-cache")]
    pub fn http_cache_tenant_scoped(
        self,
        backend: std::sync::Arc<dyn rume_data::cache::CacheBackend>,
        config: rume_http::http_cache::HttpCacheConfig,
        policy: rume_http::http_cache::TenantKeyPolicy,
    ) -> Self {
        self.http_cache(rume_http::http_cache::HttpCacheLayer::tenant_scoped(
            backend, config, policy,
        ))
    }

    /// Register a named one-off application task for [`ApplicationMode::Task`].
    pub fn task<F, Fut, R>(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) -> Self
    where
        F: FnOnce(AppContext<E, C, S>) -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoHookResult + 'static,
    {
        self.register_task(name, description, handler);
        self
    }

    pub(crate) fn register_task<F, Fut, R>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) where
        F: FnOnce(AppContext<E, C, S>) -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoHookResult + 'static,
    {
        if let Err(err) = self.runtime.tasks.register(
            name,
            description,
            Box::new(move |ctx| Box::pin(async move { handler(ctx).await.into_hook_result() })),
        ) && self.runtime.task_error.is_none()
        {
            self.runtime.task_error = Some(err);
        }
    }

    /// Select the task name to run when executing in [`ApplicationMode::Task`].
    pub fn task_name(mut self, name: impl Into<String>) -> Self {
        self.runtime.task_name = Some(name.into());
        self
    }

    fn effective_mode(&self) -> ApplicationMode {
        self.runtime
            .process
            .as_ref()
            .and_then(|process| process.mode)
            .unwrap_or(self.runtime.mode)
    }

    /// One preflight pipeline shared by every entry point.
    ///
    /// Surfaces deferred service/package errors, resolves the module DAG, and
    /// (unless `side_effect_free`) applies package config defaults, registers
    /// module health checks, and runs package boot hooks. Inspection passes
    /// `true` so it stays free of startup side effects.
    fn prepare_application(
        &mut self,
        side_effect_free: bool,
    ) -> Result<crate::app::lifecycle::ResolvedModules, BuildError> {
        if let Some(err) = self.package_state.service_error.clone() {
            return Err(BuildError::Service(err));
        }
        if let Some(err) = self.package_state.package_error.clone() {
            return Err(BuildError::Package(err));
        }

        let resolved = crate::app::lifecycle::resolve_modules(&self.modules)?;

        if !side_effect_free {
            // Package config defaults run before the application's values are
            // considered: each closure only fills missing entries, so application
            // configuration always wins.
            for default in std::mem::take(&mut self.package_state.config_defaults) {
                if !(default.apply)(&mut self.ctx.config as &mut dyn std::any::Any) {
                    return Err(BuildError::Package(PackageError::ConfigDefault {
                        package: default.package,
                        expected_type: default.expected_type,
                        message: "application config type does not match this package default"
                            .to_string(),
                    }));
                }
            }

            for module in &resolved.startup {
                module.register_health_checks(&mut self.ctx.health_checks);
            }

            // Package boot hooks run once, after every package has registered and
            // the module graph/health checks are known, but before serving traffic.
            for (package, version, boot) in std::mem::take(&mut self.package_state.package_boots) {
                let package_ctx = PackageContext {
                    package,
                    version,
                    paths: self.ctx.paths.clone(),
                    availability: self.ctx.availability.clone(),
                    lifecycle: self.ctx.lifecycle.clone(),
                    services: self.ctx.services.clone(),
                };
                boot(package_ctx).map_err(BuildError::Package)?;
            }
        }

        Ok(resolved)
    }

    fn inspect_routes_preflight(
        mut self,
    ) -> Result<(RouteRegistry, ModuleRouteOwners), std::io::Error> {
        // Why: `Inspect` and `OpenApi` modes run `ModuleRegistry` DAG validation,
        // middleware validation, CORS config validation, `collect_and_validate_routes`,
        // and the actual Axum router merge so module cycles, misconfigured
        // middleware, invalid CORS configs, and duplicate routes fail closed
        // without starting the server. They intentionally skip `on_start`,
        // `on_ready`, and `on_shutdown` hooks so `rume list:routes` and
        // `rume openapi export` remain side-effect-free, and also skip
        // `Module::register_health_checks` (so duplicate health-check names are
        // detected by the serving build rather than inspection).
        let resolved = self.prepare_application(true)?;
        validate_middleware_config(
            &self.middleware_pipeline.middleware,
            &self.middleware_pipeline.middleware_order,
            &self.middleware_pipeline.groups,
            &self.middleware_pipeline.groups_order,
            &self.middleware_pipeline.applied_middleware,
            &self.middleware_pipeline.applied_groups,
        )?;
        if let Some(ref cors_cfg) = self.transport.cors {
            let _ = cors_cfg.build_layer().map_err(BuildError::from)?;
        }
        let app_routes = self
            .route_registry
            .read()
            .map_err(|_| BuildError::RouteRegistryPoisoned)?
            .clone();
        let (module_axum, module_routes, owners) =
            collect_and_validate_routes(&resolved.startup, &app_routes)?;
        let _merged = merge_module_router(self.router, module_axum)?;

        let final_registry = {
            let mut reg = self
                .route_registry
                .write()
                .map_err(|_| BuildError::RouteRegistryPoisoned)?;
            reg.extend(module_routes);
            self.ctx.route_registry = std::sync::Arc::new(reg.clone());
            reg.clone()
        };

        self.ctx.lifecycle.set(LifecycleState::Booted);
        self.ctx.availability.set(AvailabilityState::Live);

        Ok((final_registry, owners))
    }

    pub(crate) fn run_inspect_mode(self) -> Result<(), std::io::Error> {
        let target = self
            .runtime
            .process
            .as_ref()
            .and_then(|process| process.inspect_target);
        // Why: capture metadata before `inspect_routes_preflight` consumes the
        // builder to resolve modules and build the final route registry.
        let paths = self.ctx.paths.clone();
        let all_modules = self.modules.clone();
        let packages = self.package_state.packages.clone();
        let tasks = inspect::task_entries(&self.runtime.tasks.list());
        let extras = self.manifest_extras.clone();
        let openapi_info = self.surface.openapi_info.clone();

        let (registry, owners) = self.inspect_routes_preflight()?;
        let modules = inspect::module_entries(&all_modules, &owners);

        match target {
            Some(inspect::InspectTarget::Routes) => {
                let json =
                    serde_json::to_string(registry.routes()).unwrap_or_else(|_| "[]".to_string());
                println!("__RUME_ROUTES_JSON_START__\n{json}\n__RUME_ROUTES_JSON_END__");
            }
            Some(inspect::InspectTarget::Manifest)
            | Some(inspect::InspectTarget::Bundle)
            | None => {
                let manifest = inspect::assemble(
                    &paths,
                    &modules,
                    &packages,
                    &tasks,
                    registry.routes(),
                    &owners,
                    &extras,
                    &|key| std::env::var(key).ok(),
                )
                .map_err(|err| std::io::Error::other(err.to_string()))?;
                let json = manifest
                    .to_json_pretty()
                    .map_err(|err| std::io::Error::other(err.to_string()))?;
                println!(
                    "{}\n{json}\n{}",
                    inspect::MANIFEST_START_TAG,
                    inspect::MANIFEST_END_TAG
                );

                if target == Some(inspect::InspectTarget::Bundle) {
                    let info = openapi_info.unwrap_or_else(|| {
                        rume_http::openapi::OpenApiInfo::new("Rume API", "0.1.0")
                    });
                    let spec = registry.to_openapi(info);
                    let json = spec.to_json_string().map_err(std::io::Error::other)?;
                    println!("__RUME_OPENAPI_JSON_START__\n{json}\n__RUME_OPENAPI_JSON_END__");
                }
            }
        }

        Ok(())
    }

    pub(crate) fn run_openapi_mode(mut self) -> Result<(), std::io::Error> {
        let info = self
            .surface
            .openapi_info
            .take()
            .unwrap_or_else(|| rume_http::openapi::OpenApiInfo::new("Rume API", "0.1.0"));
        let (registry, _owners) = self.inspect_routes_preflight()?;
        let spec = registry.to_openapi(info);
        let json = spec.to_json_string().map_err(std::io::Error::other)?;
        println!("__RUME_OPENAPI_JSON_START__\n{json}\n__RUME_OPENAPI_JSON_END__");
        Ok(())
    }

    fn resolve_cli_task_name(&self) -> Option<String> {
        self.runtime
            .process
            .as_ref()
            .and_then(|process| process.task_name.clone())
            .or_else(|| self.runtime.task_name.clone())
    }

    pub(crate) async fn run_task_mode(mut self) -> Result<(), std::io::Error> {
        if let Some(err) = self.runtime.task_error.take() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                err.to_string(),
            ));
        }

        let list_mode = self
            .runtime
            .process
            .as_ref()
            .is_some_and(|process| process.task_list);
        let selected_task = self.resolve_cli_task_name();

        let resolved = self.prepare_application(false)?;
        let mut tasks = std::mem::take(&mut self.runtime.tasks);
        let mut on_shutdown = std::mem::take(&mut self.runtime.on_shutdown);
        let on_ready = std::mem::take(&mut self.runtime.on_ready);
        let shutdown_timeout = self.runtime.shutdown_timeout;
        let ctx = self.ctx.clone();
        let observability_guard = self
            .runtime
            .observability_guard
            .take()
            .or_else(rume_observability::take_global_observability_guard);

        // Why: list mode and unknown tasks must be resolved before any module
        // `on_start` runs, so a typo never boots the application.
        if list_mode {
            let list = tasks.list();
            let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            println!("__RUME_TASKS_JSON_START__\n{json}\n__RUME_TASKS_JSON_END__");
            shutdown_observability_guard(observability_guard).await;
            return Ok(());
        }
        let selected = match selected_task {
            None => {
                shutdown_observability_guard(observability_guard).await;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "no task name specified (use --rume-task <name> or RUME_TASK=<name>)",
                ));
            }
            Some(name) => match tasks.take(&name) {
                None => {
                    shutdown_observability_guard(observability_guard).await;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("unknown task '{name}'"),
                    ));
                }
                Some(handler) => (name, handler),
            },
        };

        let (_router, serve_ctx) = self.build_router_with_resolved(ctx, &resolved.startup)?;

        crate::app::lifecycle::run_startup(
            &serve_ctx,
            &resolved.startup,
            on_ready,
            &mut on_shutdown,
            shutdown_timeout,
            None,
        )
        .await?;

        // Task mode has no serving/runtime participants of its own: the app is
        // ready as soon as startup hooks complete.
        crate::app::lifecycle::publish_ready(&serve_ctx);

        let (name, handler) = selected;
        let result = handler(serve_ctx.clone())
            .await
            .map_err(|err| std::io::Error::other(format!("task '{name}' failed: {err}")));

        // Why: Always execute teardown hooks and module `on_shutdown` even if the
        // selected task was missing or returned an error so DB pools and modules
        // close cleanly.
        crate::app::lifecycle::run_shutdown(
            &serve_ctx,
            on_shutdown,
            resolved.shutdown,
            shutdown_timeout,
        )
        .await;

        shutdown_observability_guard(observability_guard).await;
        result
    }

    fn prepare_serve(mut self) -> Result<PreparedServe<E, C, S>, std::io::Error> {
        let role = self.effective_role();
        let resolved = self.prepare_application(false)?;
        let on_shutdown = std::mem::take(&mut self.runtime.on_shutdown);
        let on_ready = std::mem::take(&mut self.runtime.on_ready);
        let runtime_services = std::mem::take(&mut self.runtime.runtime_services);
        let shutdown_timeout = self.runtime.shutdown_timeout;
        let shutdown_pre_drain_delay = self.runtime.shutdown_pre_drain_delay;
        #[cfg(feature = "tls")]
        let tls = self.transport.tls.take();
        let ctx = self.ctx.clone();
        let observability_guard = self
            .runtime
            .observability_guard
            .take()
            .or_else(rume_observability::take_global_observability_guard);

        let (router, serve_ctx) = self.build_router_with_resolved(ctx, &resolved.startup)?;

        Ok(PreparedServe {
            router,
            serve_ctx,
            startup_modules: resolved.startup,
            shutdown_modules: resolved.shutdown,
            on_ready,
            on_shutdown,
            shutdown_timeout,
            shutdown_pre_drain_delay,
            runtime_services,
            role,
            #[cfg(feature = "tls")]
            tls,
            observability_guard,
        })
    }

    /// Runs the application until it shuts down.
    pub async fn run(self) -> Result<(), std::io::Error> {
        self.run_with_signal(crate::app::shutdown::shutdown_signal())
            .await
    }

    /// Runs the application with a custom shutdown signal.
    pub async fn run_with_signal<F>(mut self, signal: F) -> Result<(), std::io::Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.apply_process_overrides()?;
        match self.effective_mode() {
            ApplicationMode::Inspect => return self.run_inspect_mode(),
            ApplicationMode::OpenApi => return self.run_openapi_mode(),
            ApplicationMode::Task => return self.run_task_mode().await,
            ApplicationMode::Run => {}
        }

        let role = self.effective_role();
        if !role.runs_server() {
            return self.run_background_role(role, signal).await;
        }

        let bind_addr = self.transport.bind.clone();
        let prepared = self.prepare_serve()?;

        // --- Step 2: Bind listener ---
        let listener = TcpListener::bind(&bind_addr).await.map_err(|err| {
            std::io::Error::new(
                err.kind(),
                format!("failed to bind {bind_addr}: {err} (is the port already in use?)"),
            )
        })?;

        Self::run_with_bound_listener(prepared, listener, signal).await
    }

    /// Runs the application on an already-bound listener with a custom signal.
    pub async fn run_with_listener_and_signal<F>(
        mut self,
        listener: TcpListener,
        signal: F,
    ) -> Result<(), std::io::Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.apply_process_overrides()?;
        match self.effective_mode() {
            ApplicationMode::Inspect => return self.run_inspect_mode(),
            ApplicationMode::OpenApi => return self.run_openapi_mode(),
            ApplicationMode::Task => return self.run_task_mode().await,
            ApplicationMode::Run => {}
        }

        let role = self.effective_role();
        if !role.runs_server() {
            drop(listener);
            return self.run_background_role(role, signal).await;
        }

        let prepared = self.prepare_serve()?;
        Self::run_with_bound_listener(prepared, listener, signal).await
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn builder_does_not_own_an_observability_guard_by_default() {
        // Rume must never shut down process-global OTel state it was not given.
        let builder = Rume::new();
        assert!(builder.runtime.observability_guard.is_none());
    }

    fn test_builder() -> RumeBuilder<(), (), ()> {
        let ctx = AppContext::new(
            (),
            (),
            ProjectPaths::from_current_dir(),
            crate::app::state::Availability::new(),
            rume_http::routing::HealthChecks::new(),
            (),
        );
        RumeBuilder::new(ctx)
    }

    #[test]
    fn process_overrides_parse_prefers_argv_over_env() {
        use rume_foundation::runtime::RuntimeRole;

        let env = |key: &str| match key {
            "RUME_ROLE" => Some("worker".to_string()),
            "RUME_TASK" => Some("reindex".to_string()),
            _ => None,
        };
        let args = vec![
            "app".to_string(),
            "--rume-role=relay".to_string(),
            "--rume-task=other".to_string(),
        ];
        let overrides = ProcessOverrides::parse(env, &args, None);

        // Argv wins over env for the role, matching the task-name precedence.
        assert_eq!(overrides.role, Some(RuntimeRole::Relay));
        // Argv wins over env for the task name (previous `resolve_cli_task_name` order).
        assert_eq!(overrides.task_name.as_deref(), Some("other"));
        assert_eq!(overrides.mode, Some(ApplicationMode::Task));
    }

    #[test]
    fn unknown_rume_role_fails_closed() {
        let overrides = ProcessOverrides::parse(
            |key| (key == "RUME_ROLE").then(|| "bogus".to_string()),
            &["app".to_string()],
            None,
        );
        let err = match test_builder()
            .process_overrides(overrides)
            .into_test_parts()
        {
            Ok(_) => panic!("an unknown role must abort the boot"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("bogus"),
            "error must name the invalid value: {err}"
        );
    }

    #[test]
    fn empty_process_overrides_ignores_ambient_env() {
        let mut builder = test_builder().process_overrides(ProcessOverrides::default());
        builder
            .apply_process_overrides()
            .expect("explicit overrides apply");
        assert!(
            builder
                .runtime
                .process
                .as_ref()
                .expect("process")
                .is_empty(),
            "an explicitly supplied empty override must not read ambient env/argv"
        );
    }

    #[test]
    fn empty_rume_inspect_does_not_enable_inspect_mode() {
        let overrides = ProcessOverrides::parse(
            |key| (key == "RUME_INSPECT").then(String::new),
            &["app".to_string()],
            None,
        );
        assert_eq!(overrides.mode, None);
    }

    #[test]
    fn inspect_mode_precedence_is_openapi_then_inspect() {
        let args = vec!["app".to_string()];
        assert_eq!(
            ProcessOverrides::parse(|_| Some("openapi".into()), &args, None).mode,
            Some(ApplicationMode::OpenApi)
        );
        assert_eq!(
            ProcessOverrides::parse(|_| Some("routes".into()), &args, None).mode,
            Some(ApplicationMode::Inspect)
        );
        assert_eq!(ProcessOverrides::parse(|_| None, &args, None).mode, None);
    }

    #[test]
    fn inspect_target_is_parsed_at_the_process_boundary() {
        let args = vec!["app".to_string()];
        let overrides = ProcessOverrides::parse(
            |key| (key == "RUME_INSPECT").then(|| "routes".to_string()),
            &args,
            None,
        );
        assert_eq!(
            overrides.inspect_target,
            Some(inspect::InspectTarget::Routes)
        );

        assert_eq!(
            inspect::parse_target(|_| None, &["app".into(), "--inspect".into()]),
            Some(inspect::InspectTarget::Manifest)
        );
        assert_eq!(inspect::parse_target(|_| None, &args), None);
    }

    #[test]
    fn explicit_builder_role_wins_over_process_overrides() {
        use rume_foundation::runtime::RuntimeRole;

        let overrides = ProcessOverrides {
            role: Some(RuntimeRole::Worker),
            ..ProcessOverrides::default()
        };
        let builder = test_builder()
            .role(RuntimeRole::Relay)
            .process_overrides(overrides);
        assert_eq!(builder.effective_role(), RuntimeRole::Relay);
    }

    #[test]
    fn process_role_applies_when_builder_has_no_explicit_role() {
        use rume_foundation::runtime::RuntimeRole;

        let overrides = ProcessOverrides {
            role: Some(RuntimeRole::Worker),
            ..ProcessOverrides::default()
        };
        let builder = test_builder().process_overrides(overrides);
        assert_eq!(builder.effective_role(), RuntimeRole::Worker);
    }
}
