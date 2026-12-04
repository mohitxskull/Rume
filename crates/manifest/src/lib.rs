//! Versioned application manifest for Rume.
//!
//! The manifest is the single machine-readable description of a Rume
//! application: modules and their dependency edges, installed packages,
//! routes, configuration keys (never values), tasks, jobs, events, workflows,
//! channels, migrations, and capabilities. The dev dashboard, MCP servers, code generators, and
//! `rume doctor` all consume it instead of inventing their own inspection
//! protocols.
//!
//! # Guarantees
//!
//! - **Redacted:** configuration entries carry keys, provenance, and secret
//!   markers, never values.
//! - **Deterministic:** [`Manifest::normalize`] sorts every collection so two
//!   equivalent applications serialize identically.
//! - **Versioned:** [`SCHEMA_VERSION`] follows semver; consumers reject an
//!   unknown major version and tolerate unknown minor fields.
//! - **Bounded:** serialization enforces a byte cap ([`DEFAULT_MAX_BYTES`]).
//!
//! # Example
//!
//! ```
//! use rume_manifest::{ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry, TaskEntry};
//!
//! let manifest = ManifestBuilder::new(ProjectInfo::new("my-app"))
//!     .module(ModuleEntry::new("users"))
//!     .module(ModuleEntry::new("orders").depends_on("users"))
//!     .route(RouteEntry::new("GET", "/orders").named("orders.index"))
//!     .task(TaskEntry::new("cleanup", "Remove expired sessions"))
//!     .build()
//!     .expect("valid manifest");
//!
//! let json = manifest.to_json().expect("serializable");
//! assert!(json.contains("\"orders\""));
//! ```

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod config;
pub mod error;
pub mod manifest;
pub mod messaging;
pub mod module;
pub mod package;
pub mod project;
pub mod route;
pub mod task;

pub use config::{ConfigEntry, is_secret_key};
pub use error::ManifestError;
pub use manifest::{
    DEFAULT_MAX_BYTES, Manifest, ManifestBuilder, ManifestSection, MigrationsInfo, SCHEMA_MAJOR,
    SCHEMA_VERSION,
};
pub use messaging::{ChannelEntry, ChannelVisibility, EventEntry, JobEntry, WorkflowEntry};
pub use module::ModuleEntry;
pub use package::PackageEntry;
pub use project::ProjectInfo;
pub use route::{RouteAuth, RouteEntry, RouteParam};
pub use task::TaskEntry;
