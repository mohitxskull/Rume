//! Routing for Rume applications.
//!
//! Provides an Axum-compatible routing layer with named routes, parameter
//! validation, route groups, resource routes, redirects, and URL building.
//!
//! # Example
//!
//! ```
//! use rume_http::routing::{RouteSpec, Matcher, Router};
//!
//! let spec = RouteSpec::get("/users/{id}")
//!     .where_param("id", Matcher::Number)
//!     .r#as("users.show");
//!
//! let router = Router::<()>::new().route_spec(spec, || async { "ok" });
//! ```

pub mod group;
pub mod health;
pub mod matchers;
#[cfg(feature = "metrics")]
pub mod metrics;
/// Typed `ModelPath` extractor (requires the `model` feature).
#[cfg(feature = "model")]
pub mod model_binding;
pub mod mount_path;
pub mod registry;
pub mod resource;
pub mod router;
pub mod spec;
/// Tenant-scoped `TenantModelPath` extractor (requires `model` and `tenancy`).
#[cfg(feature = "model")]
pub mod tenant_model_binding;
pub mod validated_param;
pub mod versioning;

// Re-export the public routing surface at the module root for convenience.
pub use group::RouteGroup;
pub use health::{
    HealthCheck, HealthCheckResult, HealthChecks, HealthReport, HealthRoutesState, HealthStatus,
    health_routes,
};
pub use matchers::Matcher;
#[cfg(feature = "metrics")]
pub use metrics::{metrics_handler, metrics_routes, metrics_routes_at};
#[cfg(feature = "model")]
pub use model_binding::ModelPath;
pub use mount_path::{MountPathError, normalize_mount_path};
pub use registry::{
    RouteConflict, RouteInfo, RouteRegistry, SharedRouteRegistry, shared_route_registry,
};
pub use resource::Resource;
pub use router::Router;
pub use spec::{ParamValidationLayer, RouteSpec};
#[cfg(feature = "model")]
pub use tenant_model_binding::TenantModelPath;
pub use validated_param::ValidatedParam;
pub use versioning::{
    ApiVersion, ApiVersionExtractor, DeprecationLayer, VersionHeaderLayer, versioned_group,
};
