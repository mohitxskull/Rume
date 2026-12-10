---
title: Enterprise and RPC
description: SAML 2.0 validation, SCIM 2.0 provisioning, gRPC mounting, and GraphQL integration.
tags: [enterprise, saml, scim, grpc, graphql, rpc]
crate: rume-enterprise
capability: enterprise
version: 0.1
summary: rume-enterprise provides SAML 2.0 assertion parsing and verification plus SCIM 2.0 models and HTTP routes; rume-grpc and rume-graphql mount RPC services on the same router. Enterprise protocol support is experimental and requires caller-supplied signature verification and replay caches.
---

# Enterprise and RPC

These adapters are optional features. They mount on the same `Router` as HTTP
routes and share the application's context.

## SAML 2.0

`SamlParser` parses assertions and `SamlValidationConfig` checks conditions
(issuer, audience, time window, subject confirmation). Signature verification is
caller-supplied through `SamlSignatureVerifier`; `XmlDsigSamlVerifier` is the
provided XMLDSig implementation. A replay cache (`InMemorySamlReplayCache` or
`RedisSamlReplayCache`) rejects a reused assertion id.

Documents containing `<!DOCTYPE>` are rejected outright to prevent entity
expansion. Assertions are validated against the configured clock with a bounded
skew.

```rust
use rume::enterprise::{SamlParser, SamlValidationConfig};

let config = SamlValidationConfig::new("https://sp.example.com", ["https://idp.example.com"]);
let assertion = SamlParser::new().parse(xml)?;
assertion.validate(&config, &verifier, &replay_cache)?;
```

## SCIM 2.0

`rume::scim` exposes SCIM user/group models (`ScimUser`, `ScimGroup`,
`ScimListResponse`, `ScimErrorResponse`), a filter parser, a store trait, and
HTTP routes for `/Users` and `/Groups`. Mount them behind your bearer auth.

## gRPC

`rume::grpc::mount_grpc_routes` wraps a Tonic `Routes` in the application router
and adds `RumeGrpcTraceLayer`, which propagates the W3C trace context and request
id. `GrpcRouterExt` provides the builder form.

```rust
let app = rume::grpc::mount_grpc_routes(app, tonic_routes);
```

`AppError` maps to Tonic status codes at the service boundary.

## GraphQL

`graphql_routes_from_builder` mounts an `async_graphql` schema at `/graphql`,
applies `GraphQlConfig` limits (depth, complexity, body size), and installs
`RumeTraceExtension` for tracing.

```rust
let graphql = rume::graphql::graphql_routes_from_builder(schema, GraphQlConfig::default());
let app = router.merge(graphql);
```

## Failure modes

- SAML: unsigned assertions, expired conditions, wrong audience, and replayed ids fail validation.
- SCIM: malformed filters and wrong schemas return RFC-style SCIM error bodies.
- gRPC: a missing content type or invalid frame is rejected before your service.
- GraphQL: queries over the configured limits are rejected, and resolver errors are sanitized.

## Scope boundaries

These integrations are **experimental** (stability Tier 3). SAML requires real IdP metadata and keys; SCIM requires your store. See
[Modules](../concepts/modules.md) and [Errors](../concepts/errors.md).
