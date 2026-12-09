---
title: Roadmap
description: The public pre-1.0 roadmap for Rume.
tags: [roadmap, planning, release]
crate: tooling
capability: roadmap
version: 0.1
summary: The pre-1.0 roadmap lists what is shipped, what is in progress, and what comes after 0.1.0. It is a high-level public view; the code and CHANGELOG.md are the source of truth.
---

# Roadmap

Rume is pre-1.0. This is the public, high-level view; the code and
[CHANGELOG](../CHANGELOG.md) are the source of truth.

## Shipped in `0.1.0`

- Explicit application shell: `Rume`/`RumeBuilder`, first-class `Module` DAG
  with fail-closed preflight, topological startup and reverse shutdown.
- HTTP routing, typed extractors, RFC 9457 errors, OpenAPI, validation,
  resilience, static files, TLS/ACME.
- Persistence for SQLite/PostgreSQL/MySQL, migrations, typed models, cache,
  locks/leader election, object storage.
- Messaging: event bus, transactional outbox, job queue/worker, cron, brokers,
  mailer, webhooks.
- Security: auth schemes, RBAC/ABAC, multi-tenancy, CSRF, headers, flags,
  metering.
- Realtime WebSocket/SSE hub with presence and fan-out.
- Durable workflows, tenant-scoped runs, Saga coordination.
- Observability: tracing, W3C context, Prometheus metrics, health probes.
- CLI: scaffolding, dev loop, generators, inspect/MCP, AI helpers, migrations,
  SQL checks, workflow and package tooling.
- Docs site and MCP, testing harnesses, three workbench applications.

## In progress before `1.0`

- Trimming the dependency graph and default feature weight.
- Stabilizing the manifest, dev dashboard, and MCP tool contracts.
- More real-world examples and extension packages.
- Continued deterministic simulation, loom, and crash-recovery coverage.

## After `1.0`

- SemVer guarantees for the stable (Tier 1) surface.
- A published extension ecosystem under `extensions/`.
- Long-term support for the `0.x` line during migration.

## Out of scope

Rume is a framework, not a runtime container: it will not add a global IoC
container, annotation scanning, or hidden model callbacks.
