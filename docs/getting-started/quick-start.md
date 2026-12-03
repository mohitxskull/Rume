---
title: Quick start
description: Build the smallest Rume application and scaffold a new project with the CLI.
tags: [quickstart, hello-world, cli, scaffold]
crate: rume
capability: setup
version: 0.1
summary: The smallest Rume app is Rume::new().get("/", handler).run().await, built on Axum and Tokio. The rume new command scaffolds a complete project with configuration, migrations, SQL assets, and a health handler.
---

# Quick start

> Pre-1.0: examples track the current `0.1.x` API.

## Minimal application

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

`Rume::new()` returns a `RumeBuilder`. `get`, `post`, `route`, and
`route_spec` register handlers; `run` starts the server with graceful shutdown.
See [Routing](../guides/routing.md).

## Scaffold a project

```bash
rume new my-app --dialect sqlite   # or postgres, mysql
cd my-app
cp .env.example .env
cargo run
```

The scaffold includes:

- `config/app.toml` plus `.env` / `.env.example`
- `src/main.rs`, `src/app.rs`, `src/routes.rs`, `src/handlers/`
- `src/migrations.rs`, `src/queries.rs`, `src/repository.rs`
- `sql/items/*.sql` and `migrations/*.up.sql` / `*.down.sql`

## Develop with live reload

```bash
rume dev
```

`rume dev` watches source, config, migrations, and SQL by default, runs pending
migrations before the first boot, and supervises the configured runtime roles
(`server`, `worker`, `scheduler`, `relay`). See the [CLI reference](../reference/cli.md).

## Where to go next

- [Modules](../concepts/modules.md) for domain boundaries and dependencies.
- [Configuration](../concepts/configuration.md) for layered settings.
- [Errors](../concepts/errors.md) for RFC 9457 responses.
- [Testing](../guides/testing.md) before your first deployment.
