---
title: Configuration
description: Layered TOML configuration, environment resolution, typed loading, and secret redaction.
tags: [configuration, env, toml, secrets, figment]
crate: rume-foundation
capability: configuration
version: 0.1
summary: Rume loads configuration from config/app.toml plus environment and local overlays using Figment, with the active environment chosen from RUME_ENV, RAILS_ENV, or NODE_ENV. Applications deserialize typed structs with rume::config::load, and secrets are redacted by default in diagnostics.
---

# Configuration

Configuration is declarative: TOML files under `config/` are merged, then
deserialized into your own typed structs.

## File precedence

Loaded in ascending precedence (later files override earlier ones):

```text
config/app.toml
config/app.<env>.toml
config/app.local.toml
config/app.<env>.local.toml
```

The active environment is resolved as:

1. `RUME_ENV`
2. `RAILS_ENV`
3. `NODE_ENV`
4. `test` when running in the test harness
5. `development`

Environment names must match `^[A-Za-z0-9_-]+$`; invalid values are ignored to
prevent path traversal.

## Example

```toml
# config/app.toml
[app]
name = "my-app"
port = 3000

[database]
url = "sqlite://app.db"
```

```rust
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct AppConfig {
    app: AppSection,
    database: DatabaseSection,
}

#[derive(Debug, Deserialize)]
struct AppSection { name: String, port: u16 }

#[derive(Debug, Deserialize)]
struct DatabaseSection { url: String }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config: AppConfig = rume::config::load()?;
    println!("{} on {}", config.app.name, config.app.port);
    Ok(())
}
```

`load_in(dir)` and `load_for_env(env)` load from an explicit directory or
environment. `load_raw`, `load_raw_pretty`, and `load_with_provenance` expose
the merged value or per-key source map.

## Environment variables

Environment variables are handled separately from TOML merging. `rume::env`
loads `.env`, `.env.<env>`, and environment-specific local files into a typed
`ResolvedEnv`, with process values taking precedence. `DATABASE_URL` is also
read directly by the CLI's database commands when no `database.url` is set.

```bash
RUME_ENV=production
DATABASE_URL=postgres://user:pass@localhost/app
```

Never commit `.env`; keep `.env.example` as the documented template.

## Secrets

Secret values use `secrecy::SecretString` and redacted `Debug` output. The CLI
prints redacted values unless you explicitly pass `--unredacted`:

```bash
rume config check
rume config explain database.url
rume env check --all
```

See the [CLI reference](../reference/cli.md).

## Related

- [Project structure](../getting-started/project-structure.md)
- [Errors](errors.md)
