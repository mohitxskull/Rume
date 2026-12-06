//! Atomic primitives that switch to `loom` under `--cfg loom`.
//!
//! Production builds compile against `std::sync::atomic`; the `loom` model
//! checker substitutes its instrumented atomics so concurrency tests can
//! exhaustively explore interleavings without any runtime cost in production.

#[cfg(not(rume_loom))]
pub(crate) use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(rume_loom)]
pub(crate) use loom::sync::atomic::{AtomicU8, Ordering};
