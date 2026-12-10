---
title: Rume
description: Documentation landing page for the Rume Rust web framework.
tags: [overview, index, axum, rust]
crate: rume
capability: overview
version: 0.1
summary: Rume is an explicit, typed application shell for Axum. This page is the entry point to the documentation tree, grouping getting-started material, core concepts, practical guides, and the CLI reference.
---

# Rume

Rume is an explicit, typed, production-ready application shell for
[Axum](https://github.com/tokio-rs/axum). It is a framework, not a runtime
container: dependencies, transactions, middleware, and lifecycle hooks stay in
plain Rust code.

> **Pre-1.0.** Rume is `0.1.x` (Rust Edition 2024, MSRV `1.96`). Public APIs,
> configuration schemas, and behavior may change between releases.

## Hello, Rume

```rust
use rume::Rume;

#[tokio::main]
async fn main() -> Result<(), std::io::Error> {
    Rume::new()
        .get("/", || async { "Hello, Rume!" })
        .run()
        .await
}
```

## Start here

| Page | What it covers |
|---|---|
| [Installation](getting-started/installation.md) | Toolchain, dependency, features, CLI. |
| [Quick start](getting-started/quick-start.md) | Smallest app and a scaffolded project. |
| [Project structure](getting-started/project-structure.md) | Workspace and scaffolded project layout. |

## Concepts

| Page | What it covers |
|---|---|
| [Modules](concepts/modules.md) | `Module` trait, dependencies, encapsulated state. |
| [Lifecycle](concepts/lifecycle.md) | Startup order, graceful shutdown, readiness. |
| [Configuration](concepts/configuration.md) | Layered TOML/env loading and secrets. |
| [Errors](concepts/errors.md) | `AppError` and RFC 9457 Problem Details. |

## Guides

| Page | What it covers |
|---|---|
| [Routing](guides/routing.md) | Handlers, `RouteSpec`, parameter matchers. |
| [Middleware](guides/middleware.md) | Named middleware, groups, Tower layers. |
| [Persistence](guides/persistence.md) | Pools, transactions, migrations, SQL assets. |
| [Data models](guides/data-models.md) | Optional `Model` derive, typed columns, `ModelQuery`. |
| [Workflows](guides/workflows.md) | Durable runs, steps and sleeps, SQL journal, leases, recovery. |
| [Broadcasting](guides/broadcasting.md) | Channels, broadcast events, presence, queued delivery, realtime transport. |
| [Views](guides/views.md) | `Html`, `html!`, head metadata, streaming, suspense, live fragments, UI primitives. |
| [Packages](guides/packages.md) | `RumePackage`, registrar contributions, migrations, assets, version requirements. |
| [Runtime and services](guides/runtime-and-services.md) | `RuntimeService`, roles, service bindings, HTTP transport. |
| [Ops surface](guides/ops.md) | Protected `/_ops` inspection, capabilities, fail-closed auth. |
| [Dev dashboard](guides/dev-dashboard.md) | `rume dev` supervisor, dashboard endpoints, infrastructure provisioning. |
| [MCP servers](guides/mcp.md) | `rume mcp` (stdio or HTTP), AI rule/prompt commands, and the installable skill. |
| [Testing](guides/testing.md) | `TestApp`, `TestServer`, fluent `TestClient`, assertion suite. |
| [Observability](guides/observability.md) | Tracing, metrics, health probes. |
| [Auth and security](guides/auth-and-security.md) | Auth schemes, policies, CSRF, headers, flags, metering. |
| [Multi-tenancy](guides/multi-tenancy.md) | Tenant resolution, isolation strategies, quotas. |
| [Outbox and jobs](guides/outbox-and-jobs.md) | Transactional outbox, job worker, retries, cron. |
| [Workflows and sagas](guides/workflows-and-sagas.md) | Durable runs, leases, recovery, Saga compensation. |
| [Realtime](guides/realtime.md) | WebSocket/SSE, channels, presence, tickets. |
| [Enterprise and RPC](guides/enterprise-and-rpc.md) | SAML, SCIM, gRPC, GraphQL. |

## Reference

| Page | What it covers |
|---|---|
| [CLI](reference/cli.md) | Every `rume` command and its flags. |
| [Stability and versioning](reference/stability.md) | SemVer policy, per-crate tiers, breaking-change rules. |

## Design principles

- **Progressive complexity** — start minimal, opt into persistence, jobs,
  security, and enterprise features when needed.
- **Explicit by construction** — no hidden DI container, classpath scanning,
  or model callbacks.
- **First-class modules** — bounded domains with explicit dependency graphs,
  cycle detection, and topological lifecycle.
- **Fail closed** — invalid configuration, missing modules, and dependency
  cycles are rejected at preflight.

The full documentation map, including the frontmatter contract used by tooling,
is in [README.md](README.md). A flat machine-readable index is in
[llms.txt](llms.txt).
