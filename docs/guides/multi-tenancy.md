---
title: Multi-tenancy
description: Tenant resolution, isolation strategies, membership checks, quotas, and tenant-scoped caches.
tags: [tenancy, isolation, resolver, quota, cache, security]
crate: rume-security
capability: tenancy
version: 0.1
summary: rume-security models tenants explicitly and isolates data through a resolver, isolation strategy, membership layer, quotas, and tenant-scoped caches. Tenant context flows through request extensions and typed extractors. Cross-tenant mismatches fail closed.
---

# Multi-tenancy

A tenant is an explicit value (`Tenant`), not an ambient global. The request
pipeline resolves one tenant per request and the persistence layer applies it.

## Resolving a tenant

`TenantLayer` runs a resolver and inserts `TenantContext` into the request.
Resolvers include `HeaderTenantResolver`, subdomain, path, and JWT-claim
variants; you can implement your own.

```rust
use rume::tenant::{HeaderTenantResolver, Tenant, TenantLayer};

let resolver = HeaderTenantResolver::new()
    .add_tenant(Tenant::new("acme-corp", "acme-corp"))
    .add_tenant(Tenant::new("globex", "globex"));

let app = router.layer(TenantLayer::new(resolver));
```

Handlers extract `TenantContext` (or `OptionalTenant` when the route is shared).
Duplicate tenant headers are rejected rather than resolved arbitrarily.

## Isolation

`TenantIsolationStrategy` and `TenantPoolRouter` decide how a tenant reaches
storage:

| Strategy | Behavior |
|---|---|
| Row-level (RLS) | One pool; every query binds the tenant predicate. |
| Schema-per-tenant | The router sets the schema/search path per tenant. |
| Database-per-tenant | The router picks a pool from a tenant map. |

The strategy is applied in one shared choke point, so a query cannot silently
escape the tenant scope. SQL that interpolates a tenant id instead of binding it
is rejected by validation.

## Membership and quotas

`TenantMembershipLayer` verifies that the authenticated user belongs to the
resolved tenant before the handler runs. `TenantQuotaStore` (in-memory or
Redis) reserves and releases quota leases; a reservation that cannot be granted
fails closed with a typed error.

## Tenant-scoped cache

`TenantScopedCache` prefixes keys with the tenant, so two tenants can never
collide on the same cache key. Redis multi-key scripts use cluster hash tags to
keep tenant keys in one slot.

## Failure modes

- An unresolved tenant on a tenant-scoped route is rejected (not defaulted).
- A user who is not a member of the tenant gets 403.
- A cross-tenant id passed to a repository returns not-found, never another
  tenant's row.
- Quota exhaustion returns a typed error instead of overcommitting.

## Scope boundaries

Rume provides the enforcement primitives; tenant provisioning, invites, and
billing remain application concerns. See
[auth and security](auth-and-security.md) for identity and
[Persistence](persistence.md) for pool and transaction APIs.
