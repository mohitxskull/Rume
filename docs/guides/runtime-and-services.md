---
title: Runtime and services
description: Supervised runtime services, process roles, typed service bindings, and the HTTP service client.
tags: [runtime, services, roles, supervisor, rpc, http-client]
crate: rume-foundation
capability: runtime
version: 0.1
summary: RuntimeService describes a long-lived background service that RuntimeSupervisor starts in order and drains in reverse under one shared budget. RuntimeRole selects which services a process runs (RUME_ROLE or --rume-role), while ServiceRegistry binds object-safe API traits to in-process or HTTP implementations with explicit tenant and trace propagation.
---

# Runtime and services

Rume separates the request lifecycle, background work, and typed module calls.

## RuntimeService

```rust
use rume::app::runtime::{
    BoxFuture, RuntimeError, RuntimeHandle, RuntimeRole, RuntimeService, RuntimeStatus,
};

#[derive(Debug)]
struct Sweeper;

impl RuntimeService for Sweeper {
    fn name(&self) -> &'static str { "sweeper" }
    fn role(&self) -> RuntimeRole { RuntimeRole::Worker }
    fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
        Box::pin(async { Ok(RuntimeHandle::new("sweeper", |_| Box::pin(async { true }))) })
    }
    fn status(&self) -> RuntimeStatus { RuntimeStatus::Running }
}
```

`RuntimeStatus` is `Starting`, `Running`, `Draining`, `Stopped`, or
`Failed(message)`. `RuntimeHandle::new(name, shutdown)` wraps a one-shot shutdown
closure that receives the remaining drain budget and returns whether the service
drained cleanly.

## Supervisor

`RuntimeSupervisor::new().with_service(service).add_shared(Arc::new(service))`
collects services; `start()` starts them in registration order and returns
`RuntimeHandles`. `shutdown(timeout)` drains them in reverse order under one
shared deadline (not per service) and returns a `RuntimeShutdownReport`
(`outcomes`, `all_drained`, `failed`). A failed start drains already-started
services with `START_FAILURE_DRAIN_TIMEOUT` (5 seconds). Register a worker before
the relay that feeds it so the relay stops first.

## Roles

| `RuntimeRole` | Behavior |
|---|---|
| `All` (default) | Serve HTTP and run every registered service. |
| `Server` | Serve HTTP only. |
| `Worker` | Background job processing. |
| `Scheduler` | Cron scheduling. |
| `Relay` | Transactional outbox relay. |

`RuntimeRole::parse` accepts `all`, `server`/`http`, `worker`/`jobs`,
`scheduler`/`cron`, and `relay`/`outbox`. `runs_server` is true for `All` and
`Server`; `includes(role)` is true for `All` or the matching role.
`RumeBuilder::role` overrides the environment; otherwise `RUME_ROLE`, then
`--rume-role=<role>`, then `All` apply. `rume dev` sets both for each child.

## Service bindings

```rust
use std::sync::Arc;
use rume_app::service::{ServiceFuture, ServiceRegistry};
use rume::error::AppError;

trait OrdersApi: Send + Sync + 'static {
    fn get_order(&self, id: u64) -> ServiceFuture<'_, Result<u64, AppError>>;
}

let mut registry = ServiceRegistry::new();
registry.register::<dyn OrdersApi>(Arc::new(MyOrders)).unwrap();
let api = registry.get::<dyn OrdersApi>().unwrap();
```

API traits are object-safe: methods return `ServiceFuture<'_, T>` instead of
using `async fn`. The registry maps `TypeId` to the bound implementation; there
is no global registry, string lookup, or hidden container. `register` rejects
duplicates and `get` returns `ServiceError::Missing` when unbound; `contains`,
`len`, `is_empty`, and `bound_services` support diagnostics. `InProcess<A>` wraps
a local implementation, and remote transports implement the same trait.

## HTTP transport

```rust
use rume::client::service::{
    ServiceCallContext, ServiceClientConfig, ServiceHttpClient, TenantRequirement,
};

let client = ServiceHttpClient::new(ServiceClientConfig {
    tenant_requirement: TenantRequirement::Required,
    ..ServiceClientConfig::new("http://orders:8080", "orders-service")
})?;
let order: Order = client
    .get("/orders/7", &ServiceCallContext::new().with_tenant("acme"))
    .await?;
```

`ServiceClientConfig` carries the base URL, service identity, API version
(default `v1`), expected tenant, tenant requirement (`Optional` or `Required`),
timeouts, retry policy, and an optional circuit breaker. `ServiceCallContext`
propagates `x-request-id`, W3C `traceparent`/`tracestate`, `x-tenant-id`,
`x-on-behalf-of`, plus `x-service-identity` and `x-api-version` from the config.
Context validation happens before any I/O: a missing required tenant, a tenant
mismatch, or a malformed value fails closed. Upstream Problem Details map into
`ServiceClientError` and then `AppError` (timeouts become `504`, an open circuit
`503`, and server errors are redacted).

A gRPC transport is not part of this slice; the HTTP adapter defines the contract.

## Related

- [Modules](../concepts/modules.md)
- [Lifecycle](../concepts/lifecycle.md)
