---
title: Middleware
description: Registering named Tower middleware, applying it, and composing middleware groups.
tags: [middleware, tower, layers, groups, fail-closed]
crate: rume-app
capability: middleware
version: 0.1
summary: Rume registers middleware by alias and applies it explicitly with use_middleware, or composes aliases into groups applied with use_group. Unknown names, duplicate registrations, and unknown group members fail router construction before traffic is served.
---

# Middleware

Middleware in Rume is a Tower layer registered under a name. Registration does
not apply it; `use_middleware` (or a group) marks it for the stack.

## Register and apply

```rust
use rume::{Rume, routing::Router};
use tower_http::trace::TraceLayer;

let app = Rume::new()
    .middleware("trace", |router: Router<_>| router.layer(TraceLayer::new_for_http()))
    .use_middleware("trace")
    .get("/", || async { "ok" })
    .bind("127.0.0.1:3000");
```

Middleware wrap the router in registration order: the first registered is the
outermost layer.

## Groups

```rust
let app = Rume::new()
    .middleware("request-id", |r| r)
    .middleware("trace", |r| r)
    .middleware("compression", |r| r)
    .group("web", &["request-id", "trace", "compression"])
    .use_group("web");
```

On request entry, group members execute in the order listed; on response exit
they unwind in reverse. Place middleware that produces request context before
middleware that consumes it.

## Fail-closed validation

`build_router` returns a `MiddlewareConfigError` when:

- the same middleware name is registered twice,
- `use_middleware` names something never registered,
- `use_group` names a group never defined,
- a group lists a member that was never registered.

A misspelled name can never silently leave routes unprotected.

## Common layers

The examples use `tower-http`; add it to your project when using its layers.

- `TraceLayer` for request spans (see [Observability](observability.md)).
- CORS, compression, and body-limit helpers from `rume::transport`.
- Security headers, CSRF, and tenant resolution from `rume::security`
  and `rume::tenant`.
- `CircuitBreakerLayer` and rate limiting from `rume::resilience`.

## Module middleware

Modules can own middleware by applying layers in `register_routes`:

```rust
fn register_routes(&self, router: Router) -> Router {
    router.layer(tower_http::timeout::TimeoutLayer::new(
        std::time::Duration::from_secs(5),
    ))
}
```

See [Modules](../concepts/modules.md) and [Lifecycle](../concepts/lifecycle.md).
