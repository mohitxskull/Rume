---
title: Observability
description: Tracing initialization, W3C trace context, Prometheus metrics, and health probes.
tags: [observability, tracing, opentelemetry, metrics, prometheus, health]
crate: rume-observability
capability: observability
version: 0.1
summary: Rume installs a tracing subscriber bridged to OpenTelemetry with W3C TraceContext propagation, exposes Prometheus/OpenMetrics rendering over a MetricsRegistry, and serves structured liveness and readiness probes. The otel feature adds OTLP export, and providers are flushed during graceful shutdown.
---

# Observability

`rume-observability` provides tracing, metrics, redaction, and health state.
The facade re-exports `metrics`, `prometheus`, and `redaction`; `init_tracing`
and `try_init_tracing` are available from `rume`.

## Tracing

```rust
#[tokio::main]
async fn main() -> Result<(), std::io::Error> {
    rume::init_tracing();
    // build and run the app
    Ok(())
}
```

`init_tracing` is non-panicking: if a global subscriber already exists it is a
no-op. `try_init_tracing` returns the error instead. Filtering comes from
`RUST_LOG`, defaulting to `info`.

The subscriber combines `fmt`, an OpenTelemetry trace layer, and the
OpenTelemetry log bridge, and installs the W3C `TraceContextPropagator` so
incoming `traceparent` headers continue a trace.

## OpenTelemetry export

With the `otel` feature, set an OTLP endpoint:

```bash
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
RUST_LOG=info,rume=debug
```

For finer control, depend on `rume-observability` directly and use
`ObservabilityBuilder`:

```rust
use rume_observability::otel::ObservabilityBuilder;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = ObservabilityBuilder::new()
        .with_service_name("my-service")
        .try_init()?;
    // _guard flushes and shuts providers down when it is dropped
    Ok(())
}
```

`shutdown_global_observability()` and its async variant flush the global
providers. The application lifecycle does this during graceful shutdown.

## Metrics

```rust
use rume::metrics::MetricsRegistry;
use rume::prometheus::{render_registry, PrometheusFormat};

let registry = MetricsRegistry::new();
let body = render_registry(&registry, PrometheusFormat::Text004);
```

Mount the metrics routes with `rume::routing::metrics_routes`. `Text004` is the
Prometheus 0.0.4 exposition format; `OpenMetrics100` ends with `# EOF`.

## Health and readiness

The framework mounts `/health/live` and `/health/ready` via `health_routes`.
Liveness reports the process is up; readiness reports it can serve traffic and
is flipped unavailable before HTTP drain during shutdown.

```rust
use rume::routing::health_routes;

let router = health_routes::<(), (), ()>();
```

Module-owned checks are added with `register_health_checks` (see
[Modules](../concepts/modules.md)).

## Related

- [Lifecycle](../concepts/lifecycle.md)
- [Middleware](../guides/middleware.md)
- [Errors](../concepts/errors.md)
