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

use axum::routing::Router;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

use crate::app::builder::middleware::{AppliedStep, validate_middleware_config};
use crate::app::builder::router::{collect_and_validate_routes, merge_module_router};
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
/// Parsed once at the run boundary so [`RumeBuilder::new`] never reads ambient
/// process state. Explicit builder setters always win over these values.
#[derive(Debug, Clone, Default)]
pub struct ProcessOverrides {
    role: Option<rume_foundation::runtime::RuntimeRole>,
    mode: Option<ApplicationMode>,
    task_name: Option<String>,
    task_list: bool,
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
            crate::app::dev::DevConfig::from_env(),
        );
        // Why: resolve the environment once at the process boundary using the
        // fail-closed rule, so response rendering never reads process env.
        overrides.environment = Some(rume_foundation::error::fail_closed_environment());
        overrides
    }

    fn parse(
        env: impl Fn(&str) -> Option<String>,
        args: &[String],
        dev: Option<crate::app::dev::DevConfig>,
    ) -> Self {
        let has_arg = |name: &str| args.iter().any(|arg| arg == name);

        let inspect = env("RUME_INSPECT");
        let mode = if inspect.as_deref() == Some("openapi") || has_arg("--rume-inspect-openapi") {
            Some(ApplicationMode::OpenApi)
        } else if inspect.is_some() || has_arg("--inspect") || has_arg("--rume-inspect-routes") {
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

        let role = env("RUME_ROLE")
            .and_then(|value| rume_foundation::runtime::RuntimeRole::parse(&value))
            .or_else(|| {
                args.iter().find_map(|arg| {
                    arg.strip_prefix("--rume-role=")
                        .and_then(rume_foundation::runtime::RuntimeRole::parse)
                })
            });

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
            mode,
            task_name,
            task_list,
            dev,
            environment: None,
            inspect_target,
        }
    }

    fn is_empty(&self) -> bool {
        self.role.is_none()
            && self.mode.is_none()
            && self.task_name.is_none()
            && !self.task_list
            && self.dev.is_none()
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
    package_migrations: Migrator,
    #[cfg(feature = "static-embed")]
    package_assets: Vec<PackageAssetMount<E, C, S>>,
    config_defaults: Vec<PackageConfigDefault>,
    service_error: Option<ServiceError>,
    package_error: Option<PackageError>,
    _state: std::marker::PhantomData<fn() -> (E, C, S)>,
}

/// Optional operational, development, realtime, and OpenAPI surfaces.
struct SurfaceConfig {
    ops: Option<crate::app::ops::OpsConfig>,
    dev: Option<crate::app::dev::DevConfig>,
    dev_probes: Vec<Arc<dyn rume_foundation::runtime::DevProbe>>,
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
    process: ProcessOverrides,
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
}

impl<E, C, S> RumeBuilder<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    pub(crate) fn new(ctx: AppContext<E, C, S>) -> Self {
        let route_registry = Arc::new(std::sync::RwLock::new(ctx.route_registry.clone()));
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
                http_cache: None,
            },
            package_state: PackageState {
                packages: Vec::new(),
                package_boots: Vec::new(),
                package_migrations: Migrator::new(),
                #[cfg(feature = "static-embed")]
                package_assets: Vec::new(),
                config_defaults: Vec::new(),
                service_error: None,
                package_error: None,
                _state: std::marker::PhantomData,
            },
            surface: SurfaceConfig {
                ops: None,
                // Why: process env is read at the run boundary via
                // `ProcessOverrides`, never in `new()`.
                dev: None,
                dev_probes: Vec::new(),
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
                process: ProcessOverrides::default(),
                environment: None,
            },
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
    /// The caller's [`crate::service::ServiceFactory`] chooses the concrete
    /// implementation for the configured transport (`inproc`, `http`, or
    /// `grpc`). Parsing errors are the caller's; binding errors are deferred to
    /// preflight like [`Self::bind_service`].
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
        self.package_state
            .package_migrations
            .migrations()
            .iter()
            .map(|migration| migration.id.as_str())
    }

    /// Appends package migrations, preserving their declaration order.
    pub(crate) fn extend_package_migrations(&mut self, migrations: Migrator) {
        for migration in migrations.migrations() {
            let current = std::mem::take(&mut self.package_state.package_migrations);
            self.package_state.package_migrations = current.add_migration(migration.clone());
        }
    }

    /// Returns the migrations contributed by installed packages in installation order.
    ///
    /// Rume does not run migrations itself: the application merges this
    /// [`Migrator`] with its own and decides when to call `run_pending`.
    pub fn package_migrations(&self) -> Migrator {
        self.package_state.package_migrations.clone()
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
        self.runtime.process = overrides;
        self
    }

    /// Reads process env/argv once at the run boundary.
    fn apply_process_overrides(&mut self) {
        if self.runtime.process.is_empty() {
            self.runtime.process = ProcessOverrides::from_env_and_args();
        }
        if self.surface.dev.is_none() {
            self.surface.dev = self.runtime.process.dev.clone();
        }
        if self.runtime.environment.is_none() {
            self.runtime.environment = self.runtime.process.environment.clone();
        }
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
            .or(self.runtime.process.role)
            .unwrap_or(rume_foundation::runtime::RuntimeRole::All)
    }

    /// Decomposes the builder into the parts a test application needs.
    pub fn into_test_parts(mut self) -> Result<TestAppParts<E, C, S>, BuildError> {
        self.apply_process_overrides();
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
        let modules = inspect::module_entries(&self.modules);
        let packages = self.package_state.packages.clone();
        let tasks = inspect::task_entries(&self.runtime.tasks.list());

        let registry = self
            .inspect_routes_preflight()
            .map_err(|err| BuildError::Manifest(err.to_string()))?;

        inspect::assemble(&paths, &modules, &packages, &tasks, registry.routes())
            .map_err(|err| BuildError::Manifest(err.to_string()))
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
    pub fn realtime(mut self, hub: rume_realtime::realtime::RealtimeHub) -> Self {
        self.surface.realtime = Some(hub);
        self
    }

    /// Mounts the protected operational surface.
    ///
    /// The surface is disabled by default. [`crate::app::ops::OpsConfig`] must
    /// configure authentication; otherwise the application fails to build.
    pub fn ops(mut self, config: crate::app::ops::OpsConfig) -> Self {
        self.surface.ops = Some(config);
        self
    }

    /// Mounts the development instrumentation surface (`/_rume/dev`).
    ///
    /// Requires a bearer token and refuses to mount in production. It records
    /// a bounded ring of request traces for the `rume dev` dashboard.
    pub fn dev(mut self, config: crate::app::dev::DevConfig) -> Self {
        self.surface.dev = Some(config);
        self
    }

    /// Registers a read-only diagnostic probe for the dev dashboard.
    ///
    /// Probe names must be unique; a duplicate fails the build.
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
    pub fn http_cache(mut self, layer: rume_http::http_cache::HttpCacheLayer) -> Self {
        self.middleware_pipeline.http_cache = Some(layer);
        self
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
        self.runtime.process.mode.unwrap_or(self.runtime.mode)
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

    fn inspect_routes_preflight(mut self) -> Result<RouteRegistry, std::io::Error> {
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
        let (module_axum, module_routes) =
            collect_and_validate_routes(&resolved.startup, &app_routes)?;
        let _merged = merge_module_router(self.router, module_axum)?;

        let final_registry = {
            let mut reg = self
                .route_registry
                .write()
                .map_err(|_| BuildError::RouteRegistryPoisoned)?;
            reg.extend(module_routes);
            self.ctx.route_registry = reg.clone();
            reg.clone()
        };

        self.ctx.lifecycle.set(LifecycleState::Booted);
        self.ctx.availability.set(AvailabilityState::Live);

        Ok(final_registry)
    }

    pub(crate) fn run_inspect_mode(self) -> Result<(), std::io::Error> {
        let target = self.runtime.process.inspect_target;
        // Why: capture metadata before `inspect_routes_preflight` consumes the
        // builder to resolve modules and build the final route registry.
        let paths = self.ctx.paths.clone();
        let modules = inspect::module_entries(&self.modules);
        let packages = self.package_state.packages.clone();
        let tasks = inspect::task_entries(&self.runtime.tasks.list());

        let registry = self.inspect_routes_preflight()?;

        match target {
            Some(inspect::InspectTarget::Routes) => {
                let json =
                    serde_json::to_string(registry.routes()).unwrap_or_else(|_| "[]".to_string());
                println!("__RUME_ROUTES_JSON_START__\n{json}\n__RUME_ROUTES_JSON_END__");
            }
            Some(inspect::InspectTarget::Manifest) | None => {
                let manifest =
                    inspect::assemble(&paths, &modules, &packages, &tasks, registry.routes())
                        .map_err(|err| std::io::Error::other(err.to_string()))?;
                let json = manifest
                    .to_json_pretty()
                    .map_err(|err| std::io::Error::other(err.to_string()))?;
                println!(
                    "{}\n{json}\n{}",
                    inspect::MANIFEST_START_TAG,
                    inspect::MANIFEST_END_TAG
                );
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
        let registry = self.inspect_routes_preflight()?;
        let spec = registry.to_openapi(info);
        let json = spec.to_json_string().map_err(std::io::Error::other)?;
        println!("__RUME_OPENAPI_JSON_START__\n{json}\n__RUME_OPENAPI_JSON_END__");
        Ok(())
    }

    fn resolve_cli_task_name(&self) -> Option<String> {
        self.runtime
            .process
            .task_name
            .clone()
            .or_else(|| self.runtime.task_name.clone())
    }

    pub(crate) async fn run_task_mode(mut self) -> Result<(), std::io::Error> {
        if let Some(err) = self.runtime.task_error.take() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                err.to_string(),
            ));
        }

        let list_mode = self.runtime.process.task_list;
        let selected_task = self.resolve_cli_task_name();

        let resolved = self.prepare_application(false)?;
        let mut tasks = std::mem::take(&mut self.runtime.tasks);
        let mut on_shutdown = std::mem::take(&mut self.runtime.on_shutdown);
        let on_ready = std::mem::take(&mut self.runtime.on_ready);
        let shutdown_timeout = self.runtime.shutdown_timeout;
        let ctx = self.ctx.clone();
        let observability_guard = self.runtime.observability_guard.take();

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

        let result = if list_mode {
            let list = tasks.list();
            let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
            println!("__RUME_TASKS_JSON_START__\n{json}\n__RUME_TASKS_JSON_END__");
            Ok(())
        } else {
            match selected_task {
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "no task name specified (use --rume-task <name> or RUME_TASK=<name>)",
                )),
                Some(name) => match tasks.take(&name) {
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("unknown task '{name}'"),
                    )),
                    Some(handler) => handler(serve_ctx.clone()).await.map_err(|err| {
                        std::io::Error::other(format!("task '{name}' failed: {err}"))
                    }),
                },
            }
        };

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
        let realtime = self.surface.realtime.clone();
        let ctx = self.ctx.clone();
        let observability_guard = self.runtime.observability_guard.take();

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
            realtime,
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
        self.apply_process_overrides();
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
        self.apply_process_overrides();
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

    /// Boots modules, runs only the runtime services matching `role`, waits for
    /// the shutdown signal, drains services, then shuts modules down.
    ///
    /// Used for `worker`, `scheduler`, and `relay` processes. It never binds an
    /// HTTP listener.
    async fn run_background_role<F>(
        mut self,
        role: rume_foundation::runtime::RuntimeRole,
        signal: F,
    ) -> Result<(), std::io::Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let resolved = self.prepare_application(false)?;
        let mut on_shutdown = std::mem::take(&mut self.runtime.on_shutdown);
        let on_ready = std::mem::take(&mut self.runtime.on_ready);
        let runtime_services = std::mem::take(&mut self.runtime.runtime_services);
        let shutdown_timeout = self.runtime.shutdown_timeout;
        let shutdown_pre_drain_delay = self.runtime.shutdown_pre_drain_delay;
        let observability_guard = self.runtime.observability_guard.take();

        // Why: background roles must run the same preflight the serving path runs
        // (service/package validation, package config defaults and boot hooks,
        // module health-check registration). Building the router is the shared
        // pipeline; the router itself is discarded because this role never binds.
        let ctx = self.ctx.clone();
        let (_router, serve_ctx) = self.build_router_with_resolved(ctx, &resolved.startup)?;

        // Latched shutdown signal shared with startup hooks (`RC-01`).
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let signal_tx = shutdown_tx.clone();
        let signal_handle = tokio::spawn(async move {
            signal.await;
            let _ = signal_tx.send(true);
        });
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _signal_guard = AbortOnDrop(signal_handle);

        if let Err(err) = crate::app::lifecycle::run_startup(
            &serve_ctx,
            &resolved.startup,
            on_ready,
            &mut on_shutdown,
            shutdown_timeout,
            Some(shutdown_rx.clone()),
        )
        .await
        {
            shutdown_observability_guard(observability_guard).await;
            return Err(std::io::Error::other(err.to_string()));
        }

        let mut supervisor = rume_foundation::runtime::RuntimeSupervisor::new();
        for service in runtime_services {
            if role.includes(service.role()) {
                supervisor = supervisor.add_shared(service);
            }
        }
        if supervisor.services().is_empty() {
            tracing::warn!(
                role = role.as_str(),
                "no runtime services registered for this role; process will idle until shutdown"
            );
        }

        let handles = match supervisor.start().await {
            Ok(handles) => handles,
            Err(err) => {
                crate::app::lifecycle::run_shutdown(
                    &serve_ctx,
                    on_shutdown,
                    resolved.shutdown,
                    shutdown_timeout,
                )
                .await;
                shutdown_observability_guard(observability_guard).await;
                return Err(std::io::Error::other(err.to_string()));
            }
        };

        let mut failure_rx = handles.failure_watch();
        let failure_availability = serve_ctx.availability.clone();
        let failure_shutdown = shutdown_tx.clone();
        let failure_task = tokio::spawn(async move {
            if failure_rx.wait_for(|value| value.is_some()).await.is_ok() {
                let service = (*failure_rx.borrow()).unwrap_or("unknown");
                tracing::error!(
                    service,
                    "runtime service exited fatally; refusing traffic and shutting down"
                );
                failure_availability.set(AvailabilityState::RefusingTraffic);
                let _ = failure_shutdown.send(true);
            }
        });
        let _failure_guard = AbortOnDrop(failure_task);

        let _ = shutdown_rx.wait_for(|&shutting_down| shutting_down).await;

        let budget = rume_foundation::runtime::ShutdownBudget::new(shutdown_timeout)
            .with_pre_drain_delay(shutdown_pre_drain_delay);
        budget.pre_drain().await;

        let report = handles.shutdown_with_budget(budget).await;
        if !report.all_drained() {
            tracing::error!(
                failed = ?report.failed().collect::<Vec<_>>(),
                "runtime services failed to drain within the shutdown budget"
            );
        }

        crate::app::lifecycle::run_shutdown(
            &serve_ctx,
            on_shutdown,
            resolved.shutdown,
            budget.remaining(),
        )
        .await;
        shutdown_observability_guard(observability_guard).await;
        Ok(())
    }

    async fn run_with_bound_listener<F>(
        prepared: PreparedServe<E, C, S>,
        listener: TcpListener,
        signal: F,
    ) -> Result<(), std::io::Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let PreparedServe {
            router,
            serve_ctx,
            startup_modules,
            shutdown_modules,
            on_ready,
            mut on_shutdown,
            shutdown_timeout,
            shutdown_pre_drain_delay,
            runtime_services,
            role,
            #[cfg(feature = "tls")]
            tls,
            realtime,
            observability_guard,
        } = prepared;

        let addr = listener.local_addr()?;

        // Shutdown signal monitoring for boot hooks and server.
        // Use a watch channel instead of AtomicBool+Notify so the shutdown
        // signal latches: `rx.wait_for()` returns immediately if `send(true)`
        // already happened before the waiter registered, preventing the
        // lost-wakeup hang (RC-01).
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

        let sf_task = shutdown_tx.clone();
        let signal_handle = tokio::spawn(async move {
            signal.await;
            let _ = sf_task.send(true);
        });
        // Why: abort the signal watcher task on any early exit (startup failure,
        // bind/serve error, or cancellation) so it never leaks as a detached task.
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _signal_guard = AbortOnDrop(signal_handle);

        // --- Step 6: Start supervised runtime services before publishing Ready ---
        // Why: readiness must not be advertised until every owned background service
        // has started, so a failed start never serves traffic as ready.
        let mut supervisor = rume_foundation::runtime::RuntimeSupervisor::new();
        for service in runtime_services {
            if role.includes(service.role()) {
                supervisor = supervisor.add_shared(service);
            }
        }
        let runtime_handles = match supervisor.start().await {
            Ok(handles) => handles,
            Err(err) => {
                tracing::error!(error = %err, "failed to start runtime services; shutting down");
                serve_ctx
                    .availability
                    .set(AvailabilityState::RefusingTraffic);
                crate::app::lifecycle::run_shutdown(
                    &serve_ctx,
                    on_shutdown,
                    shutdown_modules,
                    shutdown_timeout,
                )
                .await;
                shutdown_observability_guard(observability_guard).await;
                return Err(std::io::Error::other(err));
            }
        };

        // Observe fatal service exits: refuse traffic and trigger a controlled
        // shutdown instead of serving with a dead background service.
        let mut failure_rx = runtime_handles.failure_watch();
        let failure_availability = serve_ctx.availability.clone();
        let failure_shutdown = shutdown_tx.clone();
        let failure_task = tokio::spawn(async move {
            if failure_rx.wait_for(|value| value.is_some()).await.is_ok() {
                let service = (*failure_rx.borrow()).unwrap_or("unknown");
                tracing::error!(
                    service,
                    "runtime service exited fatally; refusing traffic and shutting down"
                );
                failure_availability.set(AvailabilityState::RefusingTraffic);
                let _ = failure_shutdown.send(true);
            }
        });
        let _failure_guard = AbortOnDrop(failure_task);

        // --- Step 3–6b: Boot, module on_start, application on_ready, and Ready transition ---
        if let Err(err) = crate::app::lifecycle::run_startup(
            &serve_ctx,
            &startup_modules,
            on_ready,
            &mut on_shutdown,
            shutdown_timeout,
            Some(shutdown_rx.clone()),
        )
        .await
        {
            let report = runtime_handles.shutdown(shutdown_timeout).await;
            if !report.all_drained() {
                tracing::error!(
                    failed = ?report.failed().collect::<Vec<_>>(),
                    "runtime services failed to drain after startup failure"
                );
            }
            // Why: `run_startup` already rolled back the started modules and their
            // hooks; running the full shutdown here would shut them down twice.
            shutdown_observability_guard(observability_guard).await;
            return Err(err.into());
        }

        // --- Step 7: Serve traffic with immediate lifecycle & availability transition on shutdown ---
        let shutdown_lifecycle = serve_ctx.lifecycle.clone();
        let shutdown_availability = serve_ctx.availability.clone();
        let shutdown_realtime = realtime.clone();
        let drain_check_rx = shutdown_rx.clone();
        let (budget_tx, budget_rx) =
            tokio::sync::watch::channel(None::<rume_foundation::runtime::ShutdownBudget>);

        let graceful_signal = async move {
            let _ = shutdown_rx.wait_for(|&shutting_down| shutting_down).await;
            tracing::info!(
                "shutdown signal received: transitioning to Terminating / RefusingTraffic"
            );
            // Readiness flips before the pre-drain delay, but the accept loop is
            // still serving because this future has not completed yet.
            shutdown_lifecycle.set(LifecycleState::Terminating);
            shutdown_availability.set(AvailabilityState::RefusingTraffic);

            // One budget for the whole shutdown, created on signal receipt.
            let budget = rume_foundation::runtime::ShutdownBudget::new(shutdown_timeout)
                .with_pre_drain_delay(shutdown_pre_drain_delay);
            let _ = budget_tx.send(Some(budget));
            budget.pre_drain().await;

            // Why: initiate_shutdown only broadcasts the shutdown signal so the HTTP/TLS
            // accept loop exits immediately instead of blocking on connection drain.
            if let Some(hub) = shutdown_realtime {
                hub.initiate_shutdown();
            }
        };

        let result = {
            #[cfg(feature = "tls")]
            {
                if let Some(tls_config) = tls {
                    println!("listening on https://{addr}");
                    rume_http::tls::serve_tls_listener(
                        listener,
                        router.with_state(serve_ctx.clone()),
                        &tls_config,
                        graceful_signal,
                        shutdown_timeout,
                    )
                    .await
                } else {
                    println!("listening on http://{addr}");
                    serve_plain_http(
                        listener,
                        router.with_state(serve_ctx.clone()),
                        graceful_signal,
                        shutdown_timeout,
                    )
                    .await
                }
            }
            #[cfg(not(feature = "tls"))]
            {
                println!("listening on http://{addr}");
                serve_plain_http(
                    listener,
                    router.with_state(serve_ctx.clone()),
                    graceful_signal,
                    shutdown_timeout,
                )
                .await
            }
        };

        // --- Step 7b: Drain everything from the budget created on signal receipt ---
        // Why: services, realtime connections, and module hooks previously each
        // received a full `shutdown_timeout`, so total shutdown could be a
        // multiple of it. Reusing the signal-time budget (after the pre-drain
        // already ran while HTTP was still serving) bounds the whole sequence.
        let budget = (*budget_rx.borrow())
            .unwrap_or_else(|| rume_foundation::runtime::ShutdownBudget::new(shutdown_timeout));

        let runtime_report = runtime_handles.shutdown_with_budget(budget).await;
        if !runtime_report.all_drained() {
            tracing::error!(
                failed = ?runtime_report.failed().collect::<Vec<_>>(),
                "runtime services failed to drain within the shutdown budget"
            );
        }

        // Why the realtime hub stays special-cased here: `RealtimeHub` also
        // implements `RuntimeService`, but the builder must (a) mount it as an
        // `axum::Extension` for handlers, (b) call `initiate_shutdown` as soon as
        // the signal fires so streams stop accepting work, and (c) distinguish a
        // signalled drain (`wait_drained`) from a forced shutdown. A supervised
        // service handle cannot express the Extension mount or that early/late
        // split without changing serve semantics.
        if let Some(hub) = realtime {
            if *drain_check_rx.borrow() {
                let _ = budget.run(hub.wait_drained()).await;
            } else {
                let _ = budget.run(hub.shutdown()).await;
            }
        }

        // --- Step 8: Post-drain shutdown hooks (modules shut down in reverse topological order) ---
        crate::app::lifecycle::run_shutdown(
            &serve_ctx,
            on_shutdown,
            shutdown_modules,
            budget.remaining(),
        )
        .await;

        // --- Step 9: Flush and shut down the OpenTelemetry guard this app owns, if any (`RC-06`) ---
        shutdown_observability_guard(observability_guard).await;

        result.map_err(|err| {
            std::io::Error::new(err.kind(), format!("server error on {addr}: {err}"))
        })
    }
}

/// Shuts down an observability guard only when this application owns one.
async fn shutdown_observability_guard(guard: Option<rume_observability::ObservabilityGuard>) {
    if let Some(guard) = guard {
        guard.shutdown_async().await;
    }
}

struct PreparedServe<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    router: Router<AppContext<E, C, S>>,
    serve_ctx: AppContext<E, C, S>,
    startup_modules: Vec<Arc<dyn crate::module::Module>>,
    shutdown_modules: Vec<Arc<dyn crate::module::Module>>,
    on_ready: Vec<ReadyHook<E, C, S>>,
    on_shutdown: Vec<ShutdownHook<E, C, S>>,
    shutdown_timeout: Duration,
    shutdown_pre_drain_delay: Duration,
    runtime_services: Vec<Arc<dyn rume_foundation::runtime::RuntimeService>>,
    role: rume_foundation::runtime::RuntimeRole,
    #[cfg(feature = "tls")]
    tls: Option<rume_http::tls::TlsConfig>,
    realtime: Option<rume_realtime::realtime::RealtimeHub>,
    observability_guard: Option<rume_observability::ObservabilityGuard>,
}

async fn serve_plain_http<F>(
    listener: TcpListener,
    app: Router<()>,
    graceful_signal: F,
    shutdown_timeout: Duration,
) -> Result<(), std::io::Error>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (signal_fired_tx, signal_fired_rx) = tokio::sync::oneshot::channel::<()>();
    let serve_fut = std::future::IntoFuture::into_future(
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            graceful_signal.await;
            let _ = signal_fired_tx.send(());
        }),
    );
    tokio::pin!(serve_fut);

    tokio::select! {
        res = &mut serve_fut => res,
        _ = signal_fired_rx => {
            // Why: Bound plain-HTTP post-signal connection drain by `shutdown_timeout`
            // (matching `serve_tls_listener`) so stalled/keep-alive clients cannot hang
            // graceful shutdown indefinitely and prevent `run_shutdown()` hooks from running.
            match tokio::time::timeout(shutdown_timeout, serve_fut).await {
                Ok(res) => res,
                Err(_) => {
                    tracing::warn!(
                        timeout_ms = shutdown_timeout.as_millis() as u64,
                        "plain-HTTP graceful shutdown drain timed out; force-closing remaining connections"
                    );
                    Ok(())
                }
            }
        }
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

    #[tokio::test]
    async fn shutting_down_without_an_owned_guard_is_a_noop() {
        shutdown_observability_guard(None).await;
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
    fn process_overrides_parse_precedence_matches_previous_behavior() {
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

        // Env wins over argv for the role (previous `effective_role` order).
        assert_eq!(overrides.role, Some(RuntimeRole::Worker));
        // Argv wins over env for the task name (previous `resolve_cli_task_name` order).
        assert_eq!(overrides.task_name.as_deref(), Some("other"));
        assert_eq!(overrides.mode, Some(ApplicationMode::Task));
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
