---
title: Lifecycle
description: Application startup, readiness, graceful shutdown, and module ordering.
tags: [lifecycle, shutdown, readiness, startup, signals]
crate: rume-app
capability: lifecycle
version: 0.1
summary: Rume builds and validates the application graph before serving, starts modules in topological order, and on shutdown flips readiness, drains HTTP, stops modules and runtime services in reverse order, then flushes observability providers.
---

# Lifecycle

`RumeBuilder::run` owns the process lifecycle. It fails closed on invalid
configuration or a broken module graph rather than serving a partial app.

## Startup

1. Builder configuration is assembled: router, middleware, modules, runtime
   services, bind address, and shutdown timeout.
2. Module dependencies are resolved and validated. Missing dependencies and
   cycles abort startup. (See [Modules](modules.md).)
3. `on_start` runs for each module in topological order, dependencies first.
4. Supervised runtime services (workers, relays, schedulers) start.
5. The HTTP server binds and begins accepting traffic. Readiness reflects
   whether the app is able to serve.

If a module hook fails, startup aborts and already-started modules are shut
down in reverse order.

## Shutdown

Shutdown is triggered by a signal or by the server ending. The order is:

1. Readiness is marked unavailable, so orchestrators stop routing new traffic.
2. The HTTP server drains in-flight requests (bounded by the shutdown timeout).
3. Modules run `on_shutdown` in reverse topological order, dependents first.
4. Supervised runtime services stop in reverse start order; in-flight work is
   cancelled on lease loss.
5. OpenTelemetry providers are flushed and shut down.

`shutdown_global_observability()` and its async variant are available when an
application manages observability itself.

## Adding hooks

Application-level hooks compose with module hooks:

```rust
use rume::Rume;

let app = Rume::new()
    .on_shutdown(|_ctx| async {
        // release external resources
    })
    .bind("127.0.0.1:3000");
```

Module hooks receive a `ModuleContext`. Keep hooks short and cancellation-safe:
the shutdown timeout is finite and pending work may be dropped.

## Testing lifecycle

`TestApp::from_builder` and `TestServer::from_builder` execute module startup
hooks and run shutdown hooks in reverse topological order when dropped or shut
down. See [Testing](../guides/testing.md).

## Related

- [Modules](modules.md)
- [Configuration](configuration.md)
- [Observability](../guides/observability.md)
