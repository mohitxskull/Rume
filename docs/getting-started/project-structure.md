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
├── seeds/               # default directory for `rume db seed`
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

The framework repository is an acyclic 16-crate DAG:

| Path | Crate / purpose |
|---|---|
| `crates/core` | `rume` facade and integration tests |
| `crates/foundation` | errors, config, env, secrets, health, paths |
| `crates/observability` | tracing, metrics, Prometheus, redaction |
| `crates/data` | persistence, migrations, cache, locks, storage |
| `crates/messaging` | events, outbox, jobs, cron, brokers, mailer |
| `crates/security` | auth, tenancy, CSRF, headers, flags, metering |
| `crates/http` | routing, middleware, OpenAPI, realtime, validation |
| `crates/enterprise` | SAML, SCIM, sagas |
| `crates/app` | `Rume` builder, modules, lifecycle |
| `crates/testing` | `TestApp`, `TestServer`, harnesses |
| `crates/macro` | `embed_migrations!`, `sql_assets!`, derives |
| `crates/cli` | the `rume` CLI |
| `crates/manifest` | versioned application manifest |
| `crates/grpc`, `crates/graphql` | optional RPC integrations |
| `crates/crash`, `crates/xtask`, `fuzz/` | internal tooling |

Reference applications live under `workbench/`.

Next: [Modules](../concepts/modules.md).
