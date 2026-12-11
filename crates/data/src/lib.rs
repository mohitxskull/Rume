//! Database persistence, caching, and distributed coordination primitives for Rume.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod cache;
pub mod coordination;
#[cfg(feature = "model")]
pub mod model;
pub mod persistence;
#[cfg(feature = "redis")]
pub mod redis;
pub mod sql;
pub mod storage;

mod sync_compat;

#[cfg(feature = "metrics")]
pub use persistence::MetricsRegistryPoolExt;
