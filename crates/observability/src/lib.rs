//! Unified OpenTelemetry observability layer (traces, logs, W3C context, and metrics).
//!
//! # Provider ownership
//!
//! OpenTelemetry providers have exactly one owner per process:
//!
//! - `ObservabilityBuilder::try_init` returns an `ObservabilityGuard`. Whoever holds
//!   the guard decides when providers are flushed, and flushing is idempotent.
//! - `init_tracing` stores that guard in the process-global slot owned by
//!   `rume_observability::otel`.
//! - `take_global_observability_guard` moves the global guard to the application
//!   shutdown path, so a guard created by the one-liner `init_tracing` is flushed
//!   exactly once. `shutdown_global_observability` (and its async variant) flush it
//!   in place.
//! - Taking the guard is destructive: a second take returns `None`, so a shutdown can
//!   never flush the same providers twice.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod layer;
#[cfg(feature = "otel")]
pub mod metrics;
#[cfg(feature = "otel")]
pub mod otel;
#[cfg(feature = "otel")]
pub mod prometheus;
pub mod redaction;
pub mod trace_context;
#[cfg(not(feature = "otel"))]
pub mod tracing_init;

pub use layer::{ObservabilityLayer, ObservabilityService};
#[cfg(feature = "otel")]
pub use metrics::{
    DynamicPoolExporter, MetricsLayer, MetricsRegistry, MetricsService, MetricsSnapshot,
    PoolMetricsExporter,
};
#[cfg(feature = "otel")]
pub use otel::{
    ObservabilityBuilder, ObservabilityGuard, init_tracing, shutdown_global_observability,
    shutdown_global_observability_async, take_global_observability_guard, try_init_tracing,
};
#[cfg(feature = "otel")]
pub use prometheus::{
    OPENMETRICS_CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE, PrometheusFormat, render_metrics,
    render_openmetrics, render_prometheus, render_registry,
};
pub use redaction::{
    DEFAULT_REDACTED_PLACEHOLDER, DEFAULT_SENSITIVE_HEADERS, DEFAULT_SENSITIVE_JSON_KEYS,
    RedactionConfig,
};
pub use rume_foundation::telemetry::{PoolStatus, RequestId, X_REQUEST_ID, is_valid_request_id};
pub use trace_context::{TRACEPARENT, TRACESTATE, TraceContext};
#[cfg(not(feature = "otel"))]
pub use tracing_init::{
    ObservabilityGuard, init_tracing, shutdown_global_observability,
    shutdown_global_observability_async, take_global_observability_guard, try_init_tracing,
};
