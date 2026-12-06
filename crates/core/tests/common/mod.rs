//! Shared test fixtures, container lifecycles, and test assertions.

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub mod batches;
pub mod containers;
pub mod security_stores;
