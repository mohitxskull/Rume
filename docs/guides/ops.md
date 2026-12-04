---
title: Ops surface
description: The protected, read-only /_ops endpoints, their capabilities, and fail-closed authentication.
tags: [ops, operations, health, manifest, security]
crate: rume-app
capability: ops
version: 0.1
summary: The ops surface is an opt-in, authenticated, read-only router for runtime inspection. OpsConfig requires authentication, exposes selected capabilities (health, info, modules, routes, config), and fails application construction when auth is missing or the path is invalid.
---

# Ops surface

The ops router is opt-in, authenticated, and read-only in this iteration. It is
mounted outside user middleware so tenant or auth layers cannot accidentally
make it unreachable, but inside the framework transport layers, so request IDs,
tracing, panic catching, and body limits still apply.

## Configure

```rust
use rume::app::ops::{OpsAuth, OpsCapability, OpsConfig};

let ops = OpsConfig::at("/_ops")
    .auth(OpsAuth::bearer(std::env::var("OPS_TOKEN")?))
    .allow([OpsCapability::Health, OpsCapability::Info]);
```

Attach it with `RumeBuilder::ops(ops)`. The path must start with `/`, must not be
`/`, and may not contain `..` or `:`.

## Capabilities

| Capability | Endpoint | Contents |
|---|---|---|
| `Health` | `/_ops/health` | Availability, lifecycle, and the registered health-check report. |
| `Info` | `/_ops/info` | Service, Rume version, environment, build, PID, uptime, availability, lifecycle. |
| `Modules` | `/_ops/modules` | Module entries from the manifest. |
| `Routes` | `/_ops/routes` | Route registry from the manifest. |
| `Config` | `/_ops/config` | Configuration keys and provenance, redacted. |

`OpsConfig::at` enables all five. `allow` replaces the set, and the base path
returns `{ "path", "capabilities" }` for the mounted surface. `read_only()`
keeps the surface read-only; mutating capabilities are not implemented yet.

## Authentication

`OpsAuth::bearer(token)` requires `Authorization: Bearer <token>`, compared in
constant time. `OpsAuth::custom(authorizer)` delegates to an `OpsAuthorizer`
implementation. Missing or malformed credentials return `401 Unauthorized`.
Tokens are never formatted in `Debug` output.

## Fail closed

`OpsConfig` without `auth` is a build error (`OpsConfigError::MissingAuth`), as
is an invalid path. Loopback is not authentication: binding the server to
`127.0.0.1` does not make an unauthenticated ops surface acceptable.

## Related

- [Dev dashboard](dev-dashboard.md)
- [Observability](observability.md)
- [Configuration](../concepts/configuration.md)
