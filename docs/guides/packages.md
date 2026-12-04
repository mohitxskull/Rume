---
title: Packages
description: Explicit, versioned application packages, their registrar contributions, migrations, assets, and version requirements.
tags: [packages, modules, migrations, assets, versioning, extension]
crate: rume-app
capability: packages
version: 0.1
summary: A Rume package is an explicit value installed with RumeBuilder::package. It registers modules, middleware, tasks, migrations, assets, config defaults, and health checks through PackageRegistrar, may declare a Rume version requirement, and runs a boot hook once before the application serves traffic.
---

# Packages

A package is a value passed to `RumeBuilder::package`. It registers
contributions through a `PackageRegistrar` in installation order; there is no
auto-discovery and no global package registry. `rume::app::package` exposes the
package surface.

## The RumePackage trait

```rust
use rume::app::package::{PackageError, PackageRegistrar, RumePackage};

struct Billing;

impl RumePackage for Billing {
    fn name(&self) -> &'static str { "billing" }
    fn version(&self) -> &'static str { "0.1.0" }
    fn rume_version_req(&self) -> Option<&'static str> { Some("^0.1.0") }

    fn register<E, C, S>(
        &self,
        registrar: &mut PackageRegistrar<'_, E, C, S>,
    ) -> Result<(), PackageError>
    where
        E: Clone + Send + Sync + 'static,
        C: Clone + Send + Sync + 'static,
        S: Clone + Send + Sync + 'static,
    {
        registrar.command("billing:sync", "Sync invoices", |_ctx| async {
            Ok::<(), std::io::Error>(())
        });
        Ok(())
    }
}
```

`register` runs while the builder is composed; `boot(&PackageContext)` runs once
after every package has registered and before the application serves traffic. A
boot error aborts startup. `RumePackage` is also implemented for `Arc<T>`.

## Registrar contributions

| Method | Effect |
|---|---|
| `module(module)` | Registers a module; duplicate names fail preflight. |
| `middleware(slot, name, layer)` | Registers named middleware; `MiddlewareSlot::Global` applies it. |
| `command(name, description, handler)` / `task(...)` | Registers a named task. |
| `migration(migrator)` | Appends package migrations in declared order. |
| `assets::<A>(namespace)` / `assets_with_config` | Mounts embedded assets under `/vendor/<namespace>/...` (feature `static-embed`). |
| `config_default::<T, _>(apply)` | Contributes a typed config default. |
| `health_check(check)` | Registers a health check owned by the package. |

Duplicates fail closed: `PackageError` covers duplicate health checks,
migrations, asset namespaces, packages, and config-default type mismatches.

## Version requirements

`rume_version_req` returns `None` to opt out, or a requirement checked against
`RUME_VERSION` when the package is installed. Exact requirements (`0.1`,
`0.1.0`, `=0.1.0`) and caret requirements (`^0.1.0`) are supported; any other
operator is rejected as unparseable. A mismatch or invalid requirement aborts
application construction with `PackageError::IncompatibleRumeVersion` or
`PackageError::InvalidRumeVersionRequirement`.

## Migrations and assets

Package migrations are collected on the builder and exposed through
`RumeBuilder::package_migrations`; the application owns the database lifecycle
and decides when to run them. Migration identifiers must be unique across every
installed package.

Asset namespaces must be non-empty and may not contain control characters,
`..`, `/`, `\`, or route syntax characters (`{ } * : ? #`). A namespace can be
owned by only one package, and its routes must not collide with application or
module routes.

## Config defaults

Defaults are applied when the router is built, before the application's own
values are consulted: they only fill missing entries, so application
configuration always wins. Two packages defaulting the same key resolve in
installation order. A default whose type does not match the application config
fails closed with `PackageError::ConfigDefault`.

## Boot context

`PackageContext` carries the package `name` and `version`, `ProjectPaths`, the
application `Availability` and `Lifecycle`, and the explicit `ServiceRegistry`
available to the package.

## Scaffolding

```bash
rume package new rume-billing
rume package new rume-billing --rume-version 0.1.0
rume package new rume-billing --path ../crates/core
```

The command creates `Cargo.toml`, `src/lib.rs`, `README.md`, and `.gitignore`.
The generated dependency disables Rume default features so the package opts into
exactly what it needs. `--path` points at a local Rume crate for development;
`--rume-version` selects a released version (defaulting to the CLI version).
Invalid names are rejected and an existing directory is never overwritten.

## Related

- [Modules](../concepts/modules.md)
- [Lifecycle](../concepts/lifecycle.md)
- [CLI reference](../reference/cli.md)
