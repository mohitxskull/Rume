---
title: Routing
description: Registering handlers, using RouteSpec with parameter matchers, and inspecting the route registry.
tags: [routing, handlers, routespec, matchers, openapi]
crate: rume-http
capability: routing
version: 0.1
summary: Rume wraps Axum routing with a RouteSpec builder that records route metadata for OpenAPI and the route registry. Handlers can be registered directly on RumeBuilder or on Router, and parameter matchers such as Matcher::Number are enforced at HTTP time with a 400 on mismatch.
---

# Routing

Rume's `Router` is an Axum-compatible routing layer with named routes,
parameter validation, groups, resources, and versioning.

## Direct handlers

```rust
use rume::Rume;

#[tokio::main]
async fn main() -> Result<(), std::io::Error> {
    Rume::new()
        .get("/", || async { "home" })
        .post("/items", || async { "created" })
        .bind("127.0.0.1:3000")
        .run()
        .await
}
```

`get`, `post`, `put`, `patch`, `delete`, `any`, `route`, and `route_spec`
exist on both `RumeBuilder` and `Router`.

## RouteSpec and parameter matchers

```rust
use rume::routing::{Matcher, RouteSpec};

let spec = RouteSpec::get("/users/{id}")
    .where_param("id", Matcher::Number)
    .r#as("users.show");

// Attach it to a router or builder:
// Router::<()>::new().route_spec(spec, show_user)
```

A declared matcher is enforced at request time: `Matcher::Number` rejects
non-numeric segments with a 400 instead of passing them to the handler.
Other matchers include `Uuid` and `Slug`. Named routes (`r#as`) feed URL
building and OpenAPI operation ids.

## Path and query extraction

Handlers use Axum extractors:

```rust
use axum::extract::{Path, Query};
use serde::Deserialize;

#[derive(Deserialize)]
struct ListParams { page: Option<u32> }

async fn show(id: Path<u64>) -> String { format!("user {}", id.0) }

async fn list(Query(params): Query<ListParams>) -> String {
    format!("page {:?}", params.page)
}
```

## Router composition

```rust
use rume::routing::Router;

let api = Router::<()>::new()
    .get("/health", || async { "ok" })
    .nest("/v1", Router::<()>::new().get("/items", || async { "[]" }));
```

Also available: `RouteGroup`, `Resource`, `versioned_group` with
`ApiVersion` extraction, and `DeprecationLayer` / `VersionHeaderLayer`.

## Inspecting routes

The registry records every mounted route. From the CLI:

```bash
rume list:routes
rume list:routes --json
```

Routes also feed OpenAPI generation via `Router::openapi_spec` and
`rume openapi export`.

## Related

- [Middleware](middleware.md)
- [Errors](../concepts/errors.md)
- [CLI](../reference/cli.md)
