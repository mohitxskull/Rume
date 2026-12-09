---
title: Project structure
description: Layout of a scaffolded Rume project and of the Rume workspace itself.
tags: [project-layout, scaffold, workspace, directories]
crate: rume
capability: setup
version: 0.1
summary: A Rume project keeps configuration in config/, migrations and SQL assets in their own directories, and application code in src/. The framework repository is a multi-crate workspace with a facade crate at crates/core and the CLI at crates/cli.
---

# Project structure

## Scaffolded project

`rume new` generates this layout:

```text
my-app/
├── Cargo.toml
├── README.md            # generated quick start
├── .gitignore           # ignores .env, target, .rume and SQLite WAL files
├── .env                 # local environment (git-ignored)
├── .env.example         # documented variable template
├── config/
│   └── app.toml         # base configuration
├── migrations/
│   ├── 00000000000000_init.up.sql
│   └── 00000000000000_init.down.sql
├── sql/
│   └── items/
│       ├── create.sql
│       ├── find.sql
│       └── list.sql
├── tests/
│   └── smoke.rs         # TestClient health/404 and SQLite repository checks
└── src/
    ├── main.rs          # binary entry point
    ├── lib.rs
    ├── app.rs           # builder wiring
    ├── env.rs           # typed environment
    ├── config.rs        # typed configuration
    ├── routes.rs        # route registration
    ├── handlers/
    │   ├── mod.rs
    │   └── health.rs
    ├── migrations.rs    # embed_migrations!
    ├── queries.rs       # sql_assets!
    └── repository.rs
```

At runtime `ProjectPaths` resolves `config/`, `tmp/`, `public/`, and
`migrations/` relative to the project root.

## Configuration files

`config/app.toml` is the base. The loader merges, in ascending precedence:

```text
config/app.toml
config/app.<env>.toml
config/app.local.toml
config/app.<env>.local.toml
```

The active environment comes from `RUME_ENV`, then `RAILS_ENV`, then
`NODE_ENV`, else `test` in test harnesses or `development`. See
[Configuration](../concepts/configuration.md).

## Workspace layout

The framework repository is an acyclic 22-crate DAG:

| Path | Crate / purpose |
|---|---|
| `crates/foundation` | errors, config, env, secrets, health, paths |
| `crates/observability` | tracing, metrics, Prometheus, redaction |
| `crates/data` | persistence, migrations, models, cache, locks, storage |
| `crates/security` | auth, tenancy, CSRF, headers, flags, metering |
| `crates/messaging` | events, outbox, jobs, cron, brokers, mailer |
| `crates/enterprise` | SAML, SCIM (experimental) |
| `crates/http` | routing, middleware, OpenAPI, validation, resilience |
| `crates/grpc` | Tonic gRPC integration |
| `crates/graphql` | `async-graphql` integration |
| `crates/workflow` | durable workflows, tenant-scoped runs, Saga |
| `crates/app` | `Rume` builder, modules, lifecycle, inspect |
| `crates/manifest` | versioned application manifest |
| `crates/ai` | MCP server and `ai:*` renderers |
| `crates/realtime` | WebSocket/SSE hub, presence, fan-out |
| `crates/views` | `html!`, layouts, streaming, live fragments |
| `crates/ui` | accessible form/table/dialog primitives |
| `crates/testing` | `TestApp`, `TestServer`, harnesses |
| `crates/core` | `rume` facade and integration tests |
| `crates/macro` | `html!`, derives, `embed_migrations!`, `sql_assets!` |
| `crates/cli` | the `rume` CLI |
| `crates/crash`, `crates/xtask` | internal crash harness and automation |
| `apps/docs` | documentation site and its MCP server |
| `extensions/` | first-party add-ons built on the facade (none ship yet) |
| `skills/rume/` | agent skill with framework conventions |
| `fuzz/`, `benchmarks/load/` | excluded fuzz and load-test workspaces |

Reference applications live under `workbench/`.

Next: [Modules](../concepts/modules.md).
