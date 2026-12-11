//! Operational and development instrumentation surfaces for Rume.
//!
//! These are policy-free, mountable Axum routers kept out of the framework core
//! (`rume-app`) and the HTTP transport (`rume-http`):
//!
//! - [`ops`] (`feature = "ops"`): the protected `/_ops` runtime inspection surface.
//! - [`dev`] (`feature = "dev"`): the development-only `/_rume/dev` dashboard surface.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(feature = "dev")]
pub mod dev;

#[cfg(feature = "ops")]
pub mod ops;
