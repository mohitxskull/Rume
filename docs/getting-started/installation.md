---
title: Installation
description: Toolchain requirements, adding the Rume crate, feature flags, and installing the CLI.
tags: [install, toolchain, features, cli, cargo]
crate: rume
capability: setup
version: 0.1
summary: Rume requires Rust 1.96 or newer with Edition 2024 and defaults to the sqlite feature. Add the rume facade crate to a project, enable backend or integration features as needed, and build the rume CLI from crates/cli for scaffolding and diagnostics.
---

# Installation

Rume is pre-1.0. The crate version is `0.1.x`; APIs may change between
releases.

## Requirements

- Rust `1.96` or newer (Edition 2024, Cargo resolver 3).
- A database driver only if you enable a database feature: SQLite
  (default), PostgreSQL, or MySQL/MariaDB.
- `protoc` (`protobuf-compiler`) only for the gRPC crates or `--all-features`.

Facade features include the backend/toolkit flags (`sqlite`, `postgres`,
`mysql`, `redis`, `nats`, `rabbitmq`, `s3`, `mailer`, `tls`, `acme`,
`static-embed`, `http-client`, `webhooks`, `password`, `jwt-rsa`, `jwt-ecdsa`, `mfa`, `realtime`, `http-data`, `tenancy`,
`dns-srv`, `otel`, `schemars`) plus the
application layers `model`, `views`, `ui`, and `workflow`. `testing` is for
test builds only, and `full` enables everything except `testing`.

## Add Rume to a project

> [!WARNING]
> The `rume` crate on [crates.io](https://crates.io/crates/rume) is an
> **unrelated GPL-3.0-or-later** project (`NQMVD/rume`, a LuaJIT binding). Do not
> add it from the registry until Rume publishes `v0.1.0` under its own name.
> Depend on this repository by git or path instead.

```toml
[dependencies]
rume = { git = "https://github.com/mohitxskull/Rume" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

From a local checkout, point at the facade crate:

```toml
[dependencies]
rume = { path = "../rume/crates/core" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

`rume` is the facade crate that re-exports the framework. The default feature
is `sqlite`.

Enable features explicitly when you do not want the default:

```toml
[dependencies]
rume = { git = "https://github.com/mohitxskull/Rume", default-features = false, features = ["postgres"] }
```

Common features: `sqlite`, `postgres`, `mysql`, `redis`, `otel`, `testing`,
`tls`, `acme`, `static-embed`, `mailer`, `nats`, `rabbitmq`, `s3`, `grpc`,
`graphql`, `saml`, `scim`, `enterprise`, `http-client`, `webhooks`, `password`,
`jwt-rsa`, `jwt-ecdsa`, `mfa`, `realtime`, `http-data`, `tenancy`, `dns-srv`, `schemars`.

## Install the CLI

The `rume` binary lives in `crates/cli` (`rume-cli`).

```bash
# From the workspace checkout
cargo install --path crates/cli

# Or run it without installing
cargo run -p rume-cli -- --help
```

Verify:

```bash
rume --version
rume doctor
```

`rume doctor` validates the current project setup and can emit JSON with
`--json` or `--format json`.

## Workspace development

Inside this repository the default members are `crates/core` and `crates/cli`.
On constrained machines pass `-j 2` to Cargo commands.

```bash
cargo check -j 2 -p rume --all-features
cargo test -j 2 --workspace --lib --all-features
```

Next: [Quick start](quick-start.md) or [Project structure](project-structure.md).
