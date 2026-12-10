//! Convenience re-exports for standard Rume applications.
//!
//! This is deliberately small: generic application-building types and traits
//! only. Concrete infrastructure (brokers, mailers, stores, layers) is imported
//! from its owning module so the transport in use stays visible at the call site.

pub use crate::FromRow;
pub use crate::HasOpenApiSchema;
pub use crate::app::{AppContext, IntoBindAddr, RequestId, Rume, RumeBuilder};
pub use crate::auth::identity::AuthUser;
pub use crate::error::AppError;
pub use crate::events::{Event, EventBus};
pub use crate::module::{Module, ModuleContext};
pub use crate::routing::Router;
pub use crate::tenant::Tenant;
pub use crate::time::{Clock, SystemClock, now};
pub use crate::validation::{ValidatedJson, ValidatedQuery};
pub use axum::Json;
pub use axum::extract::{Path, State};
pub use serde::{Deserialize, Serialize};
