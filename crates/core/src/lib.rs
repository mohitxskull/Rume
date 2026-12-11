//! Rume: a complete, modular Rust application framework built on Axum.
//!
//! Rume combines progressive complexity with strong compile-time conventions.
//! Small applications start with minimal boilerplate, while enterprise applications
//! leverage built-in modules, persistence, background jobs, multi-tenancy, transactional
//! outbox, sagas, resilience, authentication, and architectural verification.
//!
//! # Hello, Rume
//!
//! ```no_run
//! use rume::Rume;
//!
//! # async fn example() -> Result<(), std::io::Error> {
//! Rume::new()
//!     .get("/", || async { "Hello, Rume!" })
//!     .run()
//!     .await
//! # }
//! ```
//!
//! # Stability Tiers & SemVer Guarantees
//!
//! Rume categorizes its subsystem APIs into explicit stability tiers with concrete pre-1.0 contracts:
//!
//! - **Stable (Tier 1)**: Core HTTP shell, application lifecycle, routing, typed configuration,
//!   RFC 9457 error contracts, and module composition
//!   (`app`, `config`, `env`, `error`, `module`, `routing`, `transport`, `util`, `time`).
//!   *Contract:* Backwards-compatible within a minor series. Breaking changes are called out in `CHANGELOG.md` with migration notes.
//! - **Evolving (Tier 2)**: Persistence, caching, resilience, realtime transport, background jobs,
//!   messaging, observability, and web security
//!   (`persistence`, `cache`, `sql`, `redis`, `storage`, `coordination`, `resilience`, `client`,
//!   `http_cache`, `static_files`, `upload`, `validation`, `pagination`, `realtime`, `jobs`,
//!   `outbox`, `cron`, `events`, `pubsub`, `broker`, `mailer`, `webhooks`, `metrics`,
//!   `prometheus`, `redaction`, `security`, `auth`, `flags`, `metering`, `manifest`).
//!   *Contract:* Controlled evolution. Backwards-compatible across minor iterations with deprecation notices before API retirement.
//! - **Experimental (Tier 3)**: Workflow/saga orchestration, enterprise SAML/SCIM, GraphQL/gRPC
//!   adapters, distributed multi-tenant coordination, typed models, OpenAPI, and UI/views
//!   (`workflow`, `saga`, `enterprise`, `graphql`, `grpc`, `tenant`, `model`, `openapi`, `ui`,
//!   `views`, `testing`).
//!   *Contract:* Active design iteration. May change across versions based on validation workloads without formal deprecation windows.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub use rume_app::app;
pub use rume_data::cache;
pub use rume_data::coordination;
pub use rume_data::persistence;
#[cfg(feature = "redis")]
pub use rume_data::redis;
pub use rume_data::sql;
pub use rume_data::storage;
#[cfg(feature = "saml")]
pub use rume_enterprise::enterprise;
pub use rume_foundation::config;
pub use rume_foundation::env;
pub use rume_foundation::error;
pub use rume_foundation::identity;
#[cfg(feature = "testing")]
pub use rume_foundation::time::TestClock;
pub use rume_foundation::time::{Clock, SystemClock, now};
pub use rume_foundation::util;
#[cfg(feature = "graphql")]
pub use rume_graphql as graphql;
#[cfg(feature = "grpc")]
pub use rume_grpc as grpc;
#[cfg(feature = "http-client")]
pub use rume_http::client;
#[cfg(feature = "http-data")]
pub use rume_http::http_cache;
#[cfg(feature = "http-data")]
pub use rume_http::pagination;
#[cfg(feature = "workflow")]
pub use rume_workflow::saga;
/// Real-time WebSocket/SSE transport plus presence migration registration.
#[cfg(feature = "realtime")]
pub mod realtime {
    pub use rume_realtime::broadcast::presence::{
        RUME_PRESENCE_MIGRATION_ID, migrations, presence_migration,
    };
    pub use rume_realtime::live::RealtimeLiveSource;
    pub use rume_realtime::realtime::*;
}
#[cfg(feature = "dev")]
pub use rume_app::app::dev;
#[cfg(feature = "ops")]
pub use rume_app::app::ops;
#[cfg(feature = "scim")]
pub use rume_enterprise::enterprise::scim::http as scim;
pub use rume_http::resilience;
pub use rume_http::static_files;
#[cfg(feature = "tls")]
pub use rume_http::tls;
pub use rume_http::transport;
pub use rume_http::upload;
pub use rume_http::validation;
pub use rume_manifest as manifest;
pub use rume_messaging::broker;
pub use rume_messaging::cron;
pub use rume_messaging::events;
pub use rume_messaging::jobs;
pub use rume_messaging::mailer;
pub use rume_messaging::outbox;
pub use rume_messaging::pubsub;
#[cfg(feature = "otel")]
pub use rume_observability::metrics;
#[cfg(feature = "otel")]
pub use rume_observability::prometheus;
pub use rume_observability::redaction;
pub use rume_security::auth;
pub use rume_security::flags;
pub use rume_security::metering;
pub use rume_security::security;
pub use rume_security::tenant;
#[cfg(feature = "testing")]
pub use rume_testing as testing;
#[cfg(feature = "ui")]
pub use rume_ui as ui;
#[cfg(feature = "views")]
pub use rume_views as views;
#[cfg(feature = "workflow")]
pub use rume_workflow as workflow;

/// Injectable clock and monotonic time.
pub mod time {
    pub use rume_foundation::time::{Clock, MonotonicInstant, SystemClock, monotonic_now, now};
    #[cfg(feature = "testing")]
    pub use rume_foundation::time::{TestClock, scope, try_clock};
}

/// Typed module service bindings.
pub mod service {
    pub use rume_app::service::*;
}

/// Telemetry, tracing, and metrics setup.
pub mod observability {
    pub use rume_observability::*;
}

pub mod prelude;

/// Optional typed model/query layer with the `Model` derive.
#[cfg(feature = "model")]
pub mod model {
    pub use rume_data::model::*;
    pub use rume_http::routing::ModelPath;
    pub use rume_macros::{Fill, Model};
}

/// OpenAPI v3.1 specification, docs UI, and `HasOpenApiSchema` derive.
pub mod openapi {
    pub use rume_http::openapi::*;
    pub use rume_macros::HasOpenApiSchema;
}

/// First-class application modules (re-exported from `rume-app` and `rume-testing`).
pub mod module {
    pub use rume_app::module::*;
    #[cfg(feature = "testing")]
    pub use rume_testing::ModuleHarness;
}

/// Outbound webhook dispatching/signing and inbound HMAC-SHA256 verification.
pub mod webhooks {
    pub use rume_http::webhooks::*;
    #[cfg(feature = "webhooks")]
    pub use rume_messaging::webhooks::*;
}

/// Routing re-exports from `rume-http` plus an `AppContext`-typed health router.
pub mod routing {
    pub use rume_http::routing::*;

    /// Routes for health checks (`/health/live` and `/health/ready`) bound to [`crate::app::AppContext`].
    ///
    /// This is the `AppContext`-specialised variant; [`rume_http::routing::health_routes`]
    /// remains available as `routing::health_routes` for other state types.
    pub fn app_health_routes<E, C, S>() -> Router<crate::app::AppContext<E, C, S>>
    where
        E: Clone + Send + Sync + 'static,
        C: Clone + Send + Sync + 'static,
        S: Clone + Send + Sync + 'static,
    {
        rume_http::routing::health_routes::<crate::app::AppContext<E, C, S>>()
    }
}

pub use app::{
    AppContext, ApplicationMode, Availability, AvailabilityState, BuildError, Environment,
    Lifecycle, LifecycleState, ProjectPaths, RequestId, Rume, RumeBuilder, TaskHandler, TaskInfo,
    TaskRegistry, X_REQUEST_ID, init_tracing, shutdown_global_observability,
    shutdown_global_observability_async, try_init_tracing,
};
pub use error::AppError;
pub use events::{DistributedEventBus, Event, EventBus};
pub use module::{Module, ModuleContext};
pub use routing::Router;
#[cfg(feature = "otel")]
pub use rume_data::MetricsRegistryPoolExt;
#[cfg(feature = "model")]
pub use rume_data::model::FillFrom;
pub use rume_data::params;
#[cfg(feature = "model")]
pub use rume_macros::{Fill, Model};
pub use rume_macros::{FromRow, HasOpenApiSchema, embed_migrations, sql_assets};

#[cfg(all(test, feature = "realtime"))]
mod tests {
    use super::*;

    #[test]
    fn presence_migration_is_registered_through_the_facade() {
        for dialect in [
            persistence::SqlDialect::Postgres,
            persistence::SqlDialect::MySql,
            persistence::SqlDialect::Sqlite,
        ] {
            let migration = realtime::presence_migration(dialect);
            assert_eq!(migration.id, realtime::RUME_PRESENCE_MIGRATION_ID);
            let migrator = persistence::migration::Migrator::new().add_migration(migration);
            assert_eq!(migrator.migrations().len(), 1);
            assert_eq!(
                migrator.migrations()[0].id,
                realtime::RUME_PRESENCE_MIGRATION_ID
            );
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn presence_migration_applies_on_sqlite_through_the_facade() {
        let backend = persistence::sqlite::SqliteBackend::in_memory()
            .await
            .expect("sqlite in-memory backend");
        let migrator = persistence::migration::Migrator::new().add_migration(
            realtime::presence_migration(persistence::SqlDialect::Sqlite),
        );
        let summary = migrator
            .run_pending(&backend)
            .await
            .expect("apply presence migration");
        assert_eq!(
            summary.applied,
            vec![realtime::RUME_PRESENCE_MIGRATION_ID.to_string()]
        );
    }
}
