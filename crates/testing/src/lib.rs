//! Testing helpers and declarative test harness for Rume applications.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod app;
pub mod assertions;
pub mod auth;
pub mod client;
pub mod events;
pub mod ext;
pub mod fixtures;
pub mod harness;
pub mod jobs;
pub mod mailer;
pub mod module_harness;
pub mod observability;
pub mod protocol;
pub mod server;
pub mod snapshots;

pub use app::{TestApp, TestAppBuilder, TestResponse, status};
pub use auth::TestJwtIssuer;
pub use client::{TestClient, TestRequest};
pub use events::TestEventBus;
pub use ext::RumeTestingExt;
#[cfg(feature = "postgres")]
pub use fixtures::PostgresSchemaFixture;
#[cfg(feature = "sqlite")]
pub use fixtures::SqliteTestFixture;
pub use fixtures::TestTransactionFixture;
pub use jobs::TestJobQueue;
pub use mailer::TestMailer;
pub use module_harness::ModuleHarness;
pub use observability::{MetricsRegistryAssertions, capture_logs};
pub use server::TestServer;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use harness::RumeTestHarness;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub mod conformance;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use conformance::{ConformanceRecord, verify_database_conformance};
