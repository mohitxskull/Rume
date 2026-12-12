//! Atomic primitives that switch to `loom` under `--cfg rume_loom`.
//!
//! Production builds compile against `std::sync::atomic`; the loom model
//! checker substitutes its instrumented atomics only in the loom test
//! configuration, so concurrency tests can exhaust interleavings without any
//! runtime cost in production.

#[cfg(not(rume_loom))]
pub(crate) use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

#[cfg(rume_loom)]
pub(crate) use loom::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
