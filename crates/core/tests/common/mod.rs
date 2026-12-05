//! Shared test fixtures, container lifecycles, and test assertions.

use std::sync::Mutex;

pub mod batches;
pub mod containers;
pub mod security_stores;

/// Shared environment lock for tests that mutate process environment variables.
pub static ENV_LOCK: Mutex<()> = Mutex::new(());
