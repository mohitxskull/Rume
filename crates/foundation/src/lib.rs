//! Foundation types, configuration, environment loading, errors, and health contracts for Rume.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod config;
pub mod env;
pub mod error;
pub mod health;
pub mod id;
pub mod identity;
pub mod paths;
pub mod runtime;
pub mod sql;
pub mod ssrf;
pub mod state;
mod sync_compat;
pub mod telemetry;
pub mod time;
pub mod util;

pub use error::{AppError, ValidationErrorDetail};
pub use health::{
    HealthCheck, HealthCheckObserver, HealthCheckResult, HealthChecks, HealthReport, HealthStatus,
};
pub use identity::{IdentityError, RequestIdentity, TenantId, UserId};
pub use paths::ProjectPaths;
pub use sql::{ParseSqlDialectError, SqlDialect};
pub use state::{
    ApplicationMode, Availability, AvailabilityState, Environment, Lifecycle, LifecycleState,
};
pub use telemetry::{PoolStatus, RequestId, X_REQUEST_ID};
