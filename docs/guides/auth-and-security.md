---
title: Auth and security
description: Authentication schemes, authorization policies, CSRF, security headers, feature flags, and metering.
tags: [auth, security, jwt, oidc, sessions, csrf, headers, flags, metering]
crate: rume-security
capability: auth
version: 0.1
summary: rume-security provides pluggable authentication schemes, authorization policies, CSRF and security-header layers, feature flags, and usage metering. Everything is explicit middleware or plain values; there is no global auth state. Fail-closed behavior is the default for missing or ambiguous credentials.
---

# Auth and security

`rume::auth` and `rume::security` are plain middleware and values. You choose
the schemes and policies an application mounts; nothing is enabled globally.

## Authentication

`AuthLayer` runs one scheme per protected subtree. Common schemes:

| Scheme | Use |
|---|---|
| `BearerTokenScheme` | Opaque tokens looked up by a caller-supplied async function. |
| `ApiKeyScheme` | `x-api-key` credentials backed by `ApiKeyStore` (in-memory or SQL). |
| `JwtVerifier` / `JwksCache` | Signed JWTs, with `ReqwestJwksFetcher` for remote JWKS. |
| OAuth2/OIDC | Authorization-code flow with `ReqwestOidcDiscoveryClient`. |
| Session stores | Cookie sessions (`RedisSessionStore`, `SqlSessionStore`). |
| TOTP / MFA | Second factors via `rume::auth::mfa`. |

```rust
use rume::auth::{AuthLayer, BearerTokenScheme};

let scheme = BearerTokenScheme::new(move |token: String| async move {
    // Return the authenticated identity or an AuthError.
    lookup_user(&token).await
});

let app = router.layer(AuthLayer::new(scheme));
```

Handlers read the identity through `Authenticated<Identity>` (required) or
`OptionalAuth` (optional). A missing or malformed credential is rejected before
the handler runs.

## Authorization

`PolicyLayer` enforces a policy against the authenticated identity and the
requested resource. `RequireAnyRole` is the common role check; RBAC/ABAC
policies can be dynamic through `DynamicPolicyService`.

```rust
use rume::auth::{PolicyLayer, policy::RequireAnyRole};

let admin = router.layer(PolicyLayer::new(RequireAnyRole::new(["admin"])));
```

## CSRF and headers

- `CsrfLayer` uses the double-submit cookie pattern (`__rume_csrf_anon` for
  anonymous requests) and rejects unsafe methods without a matching token.
- `SecurityHeadersLayer` with `SecurityHeadersConfig` sets CSP, HSTS,
  `X-Content-Type-Options`, frame options, and referrer policy.

```rust
use rume::security::{SecurityHeadersConfig, SecurityHeadersLayer};

let app = app.layer(SecurityHeadersLayer::new(SecurityHeadersConfig::default()));
```

## Feature flags and metering

`rume::flags` provides a flag registry with typed evaluation, and
`rume::metering` records bounded usage counters. Both are ordinary values the
application owns and passes to handlers; neither uses a global singleton.

## Failure modes

- Duplicate or conflicting auth headers are rejected, not merged.
- A policy with no authenticated identity fails closed.
- Secrets are compared in constant time and never appear in `Debug` output.
- CSRF tokens are required for unsafe methods; a missing token is a 403.

## Scope boundaries

Auth is middleware, not an account system: user storage, password reset, and
session lifecycle belong to the application. OIDC/JWKS discovery needs the
`http-client` feature. See [multi-tenancy](multi-tenancy.md) for tenant scoping
and [Modules](../concepts/modules.md) for mounting middleware per module.
