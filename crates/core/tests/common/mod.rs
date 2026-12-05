//! Shared test fixtures, container lifecycles, and test assertions.

use std::sync::Mutex;

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub mod batches;
pub mod containers;
pub mod security_stores;

/// Shared environment lock for tests that mutate process environment variables.
pub static ENV_LOCK: Mutex<()> = Mutex::new(());
