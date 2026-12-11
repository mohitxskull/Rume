//! Application bootstrap, lifecycle, and developer-experience helpers.

pub mod builder;
pub mod context;
pub mod lifecycle;
pub mod observability;
// Why: the operational and development surfaces now live in `rume-ops`; the
// app re-exports them so its builder and the facade keep stable paths.
pub use rume_foundation::paths;
#[cfg(feature = "dev")]
pub use rume_ops::dev;
#[cfg(feature = "ops")]
pub use rume_ops::ops;
pub mod shutdown;
pub use rume_foundation::runtime;
pub use rume_foundation::state;
pub mod task;

// Re-export the public app surface at the module root for convenience.
pub use builder::{BuildError, IntoBindAddr, MiddlewareConfigError, Rume, RumeBuilder};
pub use context::{AppContext, AppContextBuilder};
#[cfg(feature = "dev")]
pub use dev::{DevConfig, DevConfigError, DevState, DevSurfaceConfig, RequestTrace};
pub use observability::{
    ObservabilityLayer, RequestId, TRACEPARENT, TRACESTATE, TraceContext, X_REQUEST_ID,
    init_tracing, shutdown_global_observability, shutdown_global_observability_async,
    try_init_tracing,
};
#[cfg(feature = "ops")]
pub use ops::{OpsAuth, OpsCapability, OpsConfig, OpsConfigError, OpsState};
pub use paths::ProjectPaths;
// Why: packages are part of the public application surface; re-export the
// module here so `rume::app::package::RumePackage` resolves through the facade.
pub use crate::package;
pub use state::{
    ApplicationMode, Availability, AvailabilityState, Environment, Lifecycle, LifecycleState,
};
pub use task::{TaskError, TaskHandler, TaskInfo, TaskRegistry};
