//! Database persistence, caching, and distributed coordination primitives for Rume.

#![forbid(unsafe_code)]

pub mod cache;
pub mod coordination;
#[cfg(feature = "model")]
pub mod model;
pub mod persistence;
pub mod sql;
pub mod storage;

pub use persistence::MetricsRegistryPoolExt;
