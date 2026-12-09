---
title: CLI reference
description: Commands, subcommands, and flags of the rume command-line tool.
tags: [cli, commands, scaffolding, migrations, openapi, codegen, workflow, packages, mcp]
crate: tooling
capability: cli
version: 0.1
summary: The rume binary (crate rume-cli) scaffolds projects and packages, inspects env and config, runs diagnostics, lists routes, generates code and migrations, manages the database, validates SQL, runs app tasks, administers workflow runs, exports OpenAPI or TypeScript clients, serves MCP endpoints, renders agent rules and prompts, and runs a live-reload dev server. Most inspection commands support JSON output.
---

# CLI reference

Binary: `rume` (package `rume-cli`, source in `crates/cli`). Every command
accepts the global `--no-color` flag. `rume` is pre-1.0; flags may change.

```bash
rume [--no-color] <command> [args]
```

## `new`

Scaffold a new project.

```bash
rume new my-app --dialect sqlite   # sqlite (default) | postgres | mysql
rume new --path ../rume --version 0.1.0
```

- `--path <dir>` depend on a local Rume crate.
- `--version <ver>` choose the Rume version (defaults to the CLI version).
- `--dialect <dialect>` SQL placeholder style for generated queries.

## `package`

```bash
rume package new <name> [--path <dir>] [--rume-version <ver>]
rume package test
```

Scaffolds a Rume package library crate (`Cargo.toml`, `src/lib.rs`,
`README.md`, `.gitignore`). The generated dependency uses
`default-features = false`. `--path` depends on a local Rume crate;
`--rume-version` selects a released version (defaults to the CLI version).
Invalid names are rejected and an existing directory is never overwritten.
`package test` checks the package's declared `rume` dependency and runs its
tests.

## `env`

```bash
rume env check [--all] [--unredacted] [--format human|json] [--json]
rume env explain <KEY> [--json]
```

`check` inspects the resolved environment; `--all` includes inherited process
variables, `--unredacted` prints secret values. `explain` shows how one variable
resolved and always redacts secrets.

## `config`

```bash
rume config check [--unredacted] [--format human|json] [--json]
rume config explain <key> [--unredacted] [--json]
```

Prints the merged configuration or the provenance of one key (for example
`app.name` or `database.url`).

## `doctor`

Validate project setup.

```bash
rume doctor
rume doctor --json        # or --format json
```

## `list:routes`

```bash
rume list:routes [--bin <name>] [--format human|json] [--json]
```

Alias: `list-routes`. Lists every route in the registry.

## `inspect`

```bash
rume inspect [--section <section>] [--bin <name>] [--compact]
```

Prints the application manifest (project, modules, routes, config, tasks, and
more) as JSON. `--compact` emits single-line JSON.

## `skill`

```bash
rume skill install [--target claude|vscode|codex|all] [--force]
```

Writes MCP client configuration for the current project.

## `completions`

```bash
rume completions bash   # any shell supported by clap_complete
```

## `codegen`

```bash
rume codegen [--dry-run]
```

Regenerates barrel and registration files. `--dry-run` shows planned changes
without writing.

## `generate`

```bash
rume generate handler users
rume generate model user
rume generate service billing
rume generate resource order
rume generate middleware auth
rume generate module billing
```

Kinds include handler, model, service, resource, middleware, and module. A
module generator emits a `Module` implementation with its own router and a
matching integration test.

## `make:migration`

```bash
rume make:migration create_users_table
```

Alias: `make-migration`. Creates a versioned `.up.sql` / `.down.sql` pair.

## `db`

```bash
rume db status
rume db migrate
rume db rollback
rume db seed [--path seeds] [--only users,roles]
```

Hidden shortcuts: `db:status`, `db:migrate`, `db:rollback`, `db:seed`.
`status` reports the ledger and pending migrations, `migrate` applies pending
ones, `rollback` reverts the most recent, and `seed` runs `.sql` seed files
(`--only` is comma-separated).

## `sql:check`

```bash
rume sql:check [--path sql] [--migrations] [--dialect postgres|sqlite|mysql] \
  [--db] [--production] [--strict] [--format human|json] [--json]
```

Alias: `sql-check`. Validates SQL syntax, non-empty statements, balanced
delimiters, and placeholders.

- `--migrations` shorthand for `--path migrations` (conflicts with `--path`).
- `--db` verifies against the live database via `EXPLAIN`; requires
  `DATABASE_URL` or `database.url` and fails closed if unreachable.
- `--production` enables the dialect-aware migration-safety lints. Examples:
  PostgreSQL `CREATE INDEX` without `CONCURRENTLY`, adding `NOT NULL` without a
  default, column type changes, `SET NOT NULL`, non-`NOT VALID` foreign keys and
  checks, and `VACUUM FULL`; MySQL `ALTER TABLE` without an online algorithm and
  column type changes; SQLite `NOT NULL` columns without a default,
  non-constant defaults, `DROP COLUMN`, and `ADD CONSTRAINT`.
- `--strict` exits non-zero on warnings as well as errors.

## `task`

```bash
rume task list [--bin <name>] [--format human|json] [--json]
rume task run <name> [--bin <name>]
```

Lists or executes tasks registered by the application.

## `workflow`

```bash
rume workflow list [--status <status>] [--name <workflow>] [--limit 50] [--json]
rume workflow show <id> [--json]
rume workflow cancel <id> [--reason <text>]
rume workflow retry <id>
rume workflow prune [--hours 24]
rume workflow recover [--json]
```

Connects to `DATABASE_URL` (or `database.url`), ensures the workflow schema, and
administers durable runs. `list` filters by status or workflow name; `show`
prints metadata plus the journal; `cancel` records an optional reason; `retry`
resets a failed run to pending; `prune` deletes terminal runs last updated before
the cutoff; `recover` lists overdue sleeping runs (runtime recovery requeues
them). Run payloads are never printed, only metadata and byte counts.

## `openapi`

```bash
rume openapi export [--bin <name>] [--out openapi.json]
rume openapi ts [--bin <name>] [--input openapi.json] [--out client.ts]
```

`export` writes OpenAPI v3.1 JSON; `ts` generates typed TypeScript interfaces
and a fetch client, reading the spec from a file with `--input` or from the
project binary.

## `mcp`

```bash
rume mcp [--bin <name>] [--no-openapi] [--json] \
  [--read-only | --allow run-task]
rume mcp --http [ADDR] [--token <token>] [--allow-remote] [--no-auth]
```

Runs the local project MCP server: stdio by default, or the stateless
Streamable HTTP transport with `--http`. `--json` prints the tool/resource
catalog and exits; `--no-openapi` skips loading the OpenAPI spec (avoiding a
second application boot).

- `--read-only` is the explicit default and hides mutating tools; it conflicts
  with `--allow`.
- `--allow <TOOL>` opts into a mutating tool (repeatable). The only supported
  value is `run-task` (alias `run_task`); each call is audited on stderr.
- `--http [ADDR]` serves `POST /mcp` (JSON-RPC request or batch), `GET /mcp`
  (bounded SSE with `Accept: text/event-stream`), and refuses `DELETE` with
  `405`. The address defaults to `127.0.0.1:9401`.
- `--token <TOKEN>` sets the bearer token (defaults to `RUME_MCP_TOKEN`).
  `--allow-remote` permits a non-loopback bind; `--no-auth` disables auth on a
  loopback bind only and conflicts with `--token`.

Prompts: `new-module`, `new-route`, `add-migration`, `write-test`, `debug-500`,
and `review-sql`.

## `docs:mcp`

Moved out of the framework CLI. The docs MCP is served by the docs application:
run `rume-docs mcp` for stdio or use the HTTP endpoint at `/docs/mcp`
(see [MCP servers](../guides/mcp.md)).

## `ai:rules`

```bash
rume ai:rules [--format agents|claude|cursor|copilot|all] [--out <dir>]
```

Alias: `ai-rules`. Renders editor/agent rule files from the project manifest
(`AGENTS.md`, `CLAUDE.md`, `rume.mdc`, `copilot-instructions.md`). Without
`--out` the selected formats print to stdout; with `--out` one file per format
is written under the directory. `all` is only valid for `ai:rules`.

## `ai:context`

```bash
rume ai:context [--json]
```

Alias: `ai-context`. Prints compact project context for an AI prompt
(identity, modules, routes, config keys, tasks, jobs, events, capabilities).
`--json` emits the same manifest slice as structured JSON.

## `ai:prompt`

```bash
rume ai:prompt "<request>" [--format <format>] [--include <doc>]...
```

Alias: `ai-prompt`. Assembles a prompt from the request, project context, Rume
conventions, and documentation. `--format` selects the conventions embedded
(agents, claude, cursor, or copilot). `--include` may be repeated and must
resolve to a Markdown file under `docs/`; without it, request keywords select
at most three pages.

## `dev`

```bash
rume dev [--bin <name>] [--watch <path>]... [--no-migrate] \
  [--debounce-ms 300] [--role server,worker,scheduler,relay] \
  [--infra auto|docker|none] [--keep] [--fresh] [--stale-after 7d] \
  [--no-ui] [--ui-addr 127.0.0.1:9400] [--app-addr 127.0.0.1:3000]
```

Live-reload development server. Watches `src`, `config`, `migrations`, `sql`,
and `Cargo.toml` by default, runs migrations before first boot unless
`--no-migrate`, supervises the listed roles, provisions local infrastructure
according to `--infra`, and serves a dashboard unless `--no-ui`. `--fresh`
reprovisions this namespace from scratch; `--keep` leaves containers running on
exit; `--stale-after` sweeps inactive namespaces (default `7d`).

## Related

- [Installation](../getting-started/installation.md)
- [Persistence](../guides/persistence.md)
