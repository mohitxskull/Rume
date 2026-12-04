---
title: Stability and versioning
description: SemVer policy, per-crate stability tiers, and the pre-1.0 breaking-change process.
tags: [reference, semver, stability, versions, msrv]
crate: rume
capability: stability
version: 0.1
summary: Rume is pre-1.0, so minor releases may contain clean breaking changes recorded in the roadmap ledger, with no compatibility shims. This page defines what counts as breaking, the per-crate stability tiers, and the promise after 1.0.
---

# Stability and versioning

Rume is pre-1.0 (`0.1.x`, Rust Edition 2024, MSRV `1.96`). The policy differs
before and after 1.0.

## Pre-1.0 (current)

- Every crate shares the workspace version.
- **Breaking changes may ship in a minor release** (`0.1.x` → `0.2.0`). Patch
  releases contain fixes and documentation only.
- There are no deprecation shims before 1.0. Breaking changes are clean,
  migrated across the workspace, and recorded in the breaking-change ledger in
  `plans/000-world-class-dx/090-roadmap-breaking-changes.md`.
- Raising the MSRV is a minor change.

## After 1.0

- SemVer 2.0.0: major for breaking API changes, minor for additive features,
  patch for fixes.
- Raising the MSRV is a minor release.

## Per-crate tiers

| Tier | Promise | Crates |
| --- | --- | --- |
| 1 — Framework surface | Breaking changes require a ledger entry and a migration note. | `rume`, `rume-foundation`, `rume-app`, `rume-http`, `rume-data`, `rume-security`, `rume-messaging`, `rume-testing`, `rume-observability` |
| 2 — Stabilizing | APIs may change between minor releases as features settle. | `rume-views`, `rume-ui`, `rume-workflow`, `rume-manifest`, `rume-grpc`, `rume-graphql`, `rume-enterprise`, `rume-ai`, `rume-docs-mcp` |
| 3 — Tooling and internals | No API promise; may change in any release. | `rume-macros` (generated surface follows the facade), `rume-cli` (commands and flags), `rume-crash`, `xtask` |

Tier 3 does not mean unstable behavior: it means the surface is either
generated, user-facing tooling, or internal test infrastructure that follows
the needs of the tiers above it.

## What counts as breaking

- Removing or renaming a public item, or changing its signature, trait bounds,
  or object safety.
- Removing a feature flag or changing what a feature enables.
- Changing documented behavior, wire formats, SQL schemas, Redis key formats,
  or default configuration values.
- Raising the MSRV.

## What does not count as breaking

- Additive public items, new optional features, and new feature-gated
  dependencies.
- Internal implementation changes, performance work, and documentation.
- Changes to items marked `#[doc(hidden)]`.

## The 1.0 promise

Before 1.0 is tagged, the API-freeze checklist in the roadmap is completed:
every deprecated item and shim removed, `cargo public-api` diffs reviewed per
crate, benchmarks recorded as the baseline, fuzz targets run clean, and the
documentation, rustdoc examples, and workbench coverage finished.
