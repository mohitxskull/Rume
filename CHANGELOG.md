# Changelog

All notable changes to Rume are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[SemVer](https://semver.org/) once it reaches 1.0; before 1.0, breaking changes
may ship in a minor release.

## [Unreleased]

### Added

- `rume generate module <name>` plus matching tests for the handler and
  resource generators.
- `rume skill install` writes MCP client configuration for Claude/Cursor,
  VS Code, and Codex.
- `--bin` on `rume ai:rules`, `rume ai:context`, and `rume ai:prompt`.
- `rume mcp` exports the manifest and OpenAPI spec from a single application
  boot (`--rume-inspect=bundle`) and exposes `refresh_snapshot` when the host
  supports it.
- The live manifest now records route ownership per module, module routes,
  builder-contributed jobs/events/workflows/channels, `MYSQL_URL`, and
  environment-derived capabilities.
- `rume-cli` Cargo features: `sqlite` (default), `postgres`, `mysql`, `redis`,
  and `dev-infra`.
- Workspace publish metadata (`repository`, `homepage`, `documentation`,
  `keywords`, `categories`).
- Guides for auth/security, multi-tenancy, outbox/jobs, workflows/sagas,
  realtime, and enterprise/RPC; contributor and community files.

### Changed

- `rume new` scaffolds a project that runs with `rume dev` on
  `127.0.0.1:3333`; `--dialect` selects exactly one SQL backend.
- `rume dev` resolves `--app-addr` from the flag, then `HOST`/`PORT` in `.env`,
  then `127.0.0.1:3333`.
- The dev dashboard proxy uses `reqwest` with redirects and proxies disabled.
- Docs Markdown is rendered with `pulldown-cmark`.
- `parking_lot` is aligned to 0.12; `uuid` and `rume-macros` are workspace
  dependencies.

### Fixed

- `MetricsLayer` labels routes from the request `MatchedPath` instead of an
  always-missing response extension.
- `rume-ui` `Field` no longer overwrites `required`/`invalid`/`id`/
  `described_by` set on its inner input; empty tables omit `colspan="0"`.
- The SQL workflow store merges journaled step entries on claim, so a recovered
  run never re-executes a completed step.
- MySQL job claims no longer starve under `SKIP LOCKED`.
- Outbox lease loss cancels the in-flight dispatch.
- The docs site mounts `/ui`, reads `llms.txt` asynchronously, and caps MCP
  batches at 100.

### Breaking

- `LiveRegistry::insert` returns `Result<Option<LiveFragment>, LiveError>` and
  validates the target and room.
- The SQL workflow store evaluates leases on the database clock.
- `rume-cli` gates backends behind Cargo features; a gated command fails with an
  actionable message instead of silently doing nothing.

## [0.1.0] - Unreleased

Initial pre-1.0 release: the `rume` facade, 22-crate workspace, CLI, docs site,
and the three workbench applications.
