//! Unified OpenTelemetry observability layer (traces, logs, W3C context, and metrics).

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
