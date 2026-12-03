---
title: Modules
description: First-class application modules with encapsulated state, explicit dependencies, and lifecycle hooks.
tags: [modules, architecture, dependencies, lifecycle]
crate: rume
capability: modules
version: 0.1
summary: A Rume module is a domain boundary implementing the Module trait. Modules declare routes, health checks, startup and shutdown hooks, and an explicit list of dependencies that is validated and topologically ordered at preflight, with cycles rejected fail-closed.
---

# Modules

A module is a coherent, independently owned domain such as `UsersModule`,
`BillingModule`, or `OrdersModule`. Modules encapsulate their own routes,
state, middleware, health checks, and lifecycle hooks.

## The `Module` trait

```rust
use rume::module::{BoxFuture, Module, ModuleContext, ModuleHookResult};
use rume::routing::{HealthChecks, Router};

struct UsersModule;

impl Module for UsersModule {
    fn name(&self) -> &str { "users" }

    fn dependencies(&self) -> Vec<&str> { vec!["database"] }

    fn register_routes(&self, router: Router) -> Router {
        router.get("/users", || async { "[]" })
    }

    fn register_health_checks(&self, checks: &mut HealthChecks) {
        let _ = checks; // add module-owned checks here
    }

    fn on_start<'a>(&'a self, _ctx: &'a ModuleContext)
        -> BoxFuture<'a, ModuleHookResult>
    {
        Box::pin(async { Ok(()) })
    }

    fn on_shutdown<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}
```

Only `name` is required. The default `dependencies`, `register_routes`,
`register_health_checks`, `on_start`, and `on_shutdown` are no-ops.

## Registering modules

```rust
use rume::Rume;

let app = Rume::new()
    .module(UsersModule)
    .module(DatabaseModule)
    .bind("127.0.0.1:3000");

// app.run().await
```

## Dependency rules

`dependencies()` returns names, not handles. At preflight the framework
guarantees:

- Every listed dependency is registered.
- Cycles are detected and rejected before serving traffic.
- Dependencies start **before** dependents (`on_start` is topological).
- Dependents stop **before** dependencies (`on_shutdown` is reverse
  topological).

If a module's `on_start` fails, startup aborts and modules already started are
shut down in reverse order.

## Design guidance

- Keep module state private; expose services through module methods or
  `AppContext` extension state.
- Depend on module names, not on another module's internals.
- Register health checks for external resources the module owns.
- Use `ModuleContext` for framework facilities instead of reaching for
  globals.

See [Lifecycle](lifecycle.md) for startup and shutdown ordering, and
`ArchitectureRules` in `rume::module` for enforcing dependency boundaries.
