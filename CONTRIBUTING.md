# Contributing to Rume

Thanks for helping improve Rume. This document covers the local setup, the
quality gates, and the conventions we expect in a pull request.

## Prerequisites

- **Rust 1.96+** via `rustup` (Edition 2024, Cargo resolver 3).
- **`protoc`** (`protobuf-compiler`) if you build the gRPC crates or use
  `--all-features`.
- **Docker** for the container-backed tests (Postgres, MySQL, Redis, NATS,
  RabbitMQ, S3, SMTP). Unit and integration tests that do not need containers
  run without it.
- **Disk and memory:** the full workspace with `--all-features` is large; keep
  several GB free for `target/`. If linking fails with `Disk full` or
  `Bus error`, clear `target/debug/incremental`.

## Build and test

Use `-j 4` on constrained machines.

```bash
cargo fmt --all --check
cargo check -j 4 --workspace --all-features --all-targets
cargo clippy -j 4 --workspace --all-targets --all-features -- -D warnings
cargo test -j 4 --workspace --lib --all-features
cargo test -j 4 -p rume --test integration --all-features
cargo test -j 4 --workspace --doc --all-features
cargo run -j 4 -p xtask -- lint
```

Container tests read `TEST_*_URL` variables (for example `TEST_POSTGRES_URL`)
and are skipped when a service is not configured. `docker/compose.test.yml`
defines the local stack.

The repository's `AGENTS.md` (local-only, never committed) documents additional
verification commands and machine setup.

## Policies

- **Zero `unsafe`.** Every framework crate is `#![forbid(unsafe_code)]`.
- **Zero `#[ignore]` tests.** Fix the test or delete it; do not park it.
- **Deterministic tests.** No `sleep`-based synchronization; use `Notify`
  barriers, poll-until helpers, or paused time.
- **Fail closed.** Reject invalid configuration, dependency cycles, and
  ambiguous security inputs up front.
- **Root-cause fixes.** Fix the shared choke point and sibling instances of the
  same bug, not just the failing assertion.
- **Pre-1.0.** Clean, atomic breaking changes are welcome; no compatibility
  shims.

## Pull requests

- Keep PRs focused: one subsystem or one bug. Split unrelated refactors.
- Include a short description of the change, the failure it addresses, and the
  verification you ran.
- Add or update tests and docs for user-visible behavior.
- Update `CHANGELOG.md` under `[Unreleased]` for breaking changes and notable
  features.

## Commit style

Conventional prefixes (`feat:`, `fix:`, `test:`, `docs:`, `chore:`,
`refactor:`) with an imperative summary, followed by a body that explains
*why*.
