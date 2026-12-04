//! Application builder, lifecycle management, and modular composition for Rume.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod app;
pub mod module;
pub mod package;
pub mod service;

pub use app::{
    AppContext, AppContextBuilder, ApplicationMode, Availability, AvailabilityState, BuildError,
    Environment, IntoBindAddr, Lifecycle, LifecycleState, MiddlewareConfigError, ProjectPaths,
    RequestId, Rume, RumeBuilder, TaskError, TaskHandler, TaskInfo, TaskRegistry, X_REQUEST_ID,
    init_tracing, shutdown_global_observability, shutdown_global_observability_async,
    try_init_tracing,
};
pub use module::{
    ArchitectureRules, ArchitectureViolation, BoxFuture, Module, ModuleContext, ModuleError,
    ModuleHookResult, ModuleRegistry,
};
pub use package::{
    MiddlewareSlot, PackageContext, PackageError, PackageRegistrar, RUME_VERSION, RumePackage,
};
pub use service::{InProcess, ServiceError, ServiceFuture, ServiceRegistry};
