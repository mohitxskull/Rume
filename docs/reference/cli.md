---
title: CLI reference
description: Commands, subcommands, and flags of the rume command-line tool.
tags: [cli, commands, scaffolding, migrations, openapi, codegen]
crate: tooling
capability: cli
version: 0.1
summary: The rume binary (crate rume-cli) scaffolds projects, inspects env and config, runs diagnostics, lists routes, generates code and migrations, manages the database, validates SQL, runs app tasks, exports OpenAPI or TypeScript clients, and runs a live-reload dev server. Most inspection commands support JSON output.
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
```

Kinds include handler, model, service, resource, and middleware.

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
- `--production` enables production-safety lint rules for locking or rewriting
  DDL.
- `--strict` exits non-zero on warnings as well as errors.

## `task`

```bash
rume task list [--bin <name>] [--format human|json] [--json]
rume task run <name> [--bin <name>]
```

Lists or executes tasks registered by the application.

## `openapi`

```bash
rume openapi export [--bin <name>] [--out openapi.json]
rume openapi ts [--bin <name>] [--input openapi.json] [--out client.ts]
```

`export` writes OpenAPI v3.1 JSON; `ts` generates typed TypeScript interfaces
and a fetch client, reading the spec from a file with `--input` or from the
project binary.

## `dev`

```bash
rume dev [--bin <name>] [--watch <path>]... [--no-migrate] \
  [--debounce-ms 300] [--role server,worker,scheduler,relay] \
  [--no-ui] [--ui-addr 127.0.0.1:9400] [--app-addr 127.0.0.1:3000]
```

Live-reload development server. Watches `src`, `config`, `migrations`, `sql`,
and `Cargo.toml` by default, runs migrations before first boot unless
`--no-migrate`, supervises the listed roles, and serves a dashboard unless
`--no-ui`.

## Related

- [Installation](../getting-started/installation.md)
- [Persistence](../guides/persistence.md)
