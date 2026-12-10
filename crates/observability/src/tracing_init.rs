//! Tracing initialization when the OpenTelemetry SDK is not compiled in.
//!
//! These mirror the `otel`-feature entry points in [`crate::otel`] so applications can
//! call one set of functions regardless of whether the SDK is enabled. Without the SDK
//! only the `tracing` formatting subscriber is installed; there is nothing to flush or
//! shut down.

use tracing_subscriber::EnvFilter;

/// Placeholder for [`crate::otel::ObservabilityGuard`] when the SDK is not compiled in.
///
/// The application builder stores an optional guard and shuts it down on exit; without
/// the SDK there are no providers to flush, so both methods are no-ops.
#[derive(Debug, Default, Clone, Copy)]
pub struct ObservabilityGuard;

impl ObservabilityGuard {
    /// No-op: there are no providers to shut down.
    pub fn shutdown(&self) {}

    /// No-op: there are no providers to flush.
    pub async fn shutdown_async(&self) {}
}

/// Non-panicking initializer for the global tracing subscriber.
///
/// Returns `Ok(())` on success, or `Err` if a global subscriber was already set.
pub fn try_init_tracing() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .try_init()?;
    Ok(())
}

/// Initializes the tracing subscriber if one is not already installed.
pub fn init_tracing() {
    let _ = try_init_tracing();
}

/// No-op without the OpenTelemetry SDK: there is no global guard to take.
pub fn take_global_observability_guard() -> Option<ObservabilityGuard> {
    None
}

/// No-op without the OpenTelemetry SDK: there are no providers to flush.
pub fn shutdown_global_observability() {}

/// No-op without the OpenTelemetry SDK: there are no providers to flush.
pub async fn shutdown_global_observability_async() {}
