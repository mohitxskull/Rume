# CLI recipes

Status: every command below exists today unless marked **planned**. The
authoritative reference is `docs/reference/cli.md`; run `rume <command> --help`
for the installed version.

## Ground rules

- Run from the project root (the directory with `Cargo.toml`).
- Prefer `--json` (or `--format json`) and filter; do not dump the full manifest.
- Never run `--unredacted` in an agent session, and never paste its output.
- Pass `--no-color` when capturing output.
- Use `-j 2` for `cargo` on memory-constrained machines.

## Discover the app

```bash
rume inspect --compact | jq 'keys'          # discover manifest sections
rume inspect --section routes --compact     # one section only
rume list:routes --json                    # route registry
rume doctor --json                        # project setup diagnostics
```

`inspect` prints the manifest as JSON; `--section` keeps output bounded.
`list:routes` aliases to `list-routes`.

## Config and environment

```bash
rume config explain database.url           # provenance of one key, redacted
rume config check --json
rume env explain DATABASE_URL             # resolution of one variable, redacted
rume env check --json
```

`explain` is the bounded form; `check` prints the whole resolved set. Secrets
stay redacted unless `--unredacted` is passed - do not pass it.

## SQL and migrations

```bash
rume make:migration add_status_to_orders
rume sql:check --migrations --dialect sqlite --strict
rume sql:check --migrations --dialect postgres --production --json
rume db status
rume db migrate
rume db rollback
rume db seed --only users,roles
```

- `--dialect` must match the project (`sqlite`, `postgres`, `mysql`).
- `--production` adds lint rules for locking or rewriting DDL; `--strict` fails
  on warnings as well as errors.
- `--db` checks against the live database with `EXPLAIN` (needs `DATABASE_URL`
  or `database.url`) and fails closed if unreachable.
- `db rollback` reverts the most recent migration - prove it on a scratch
  database, never against shared data.
- `make:migration` creates the `.up.sql`/`.down.sql` pair; write both sides.

## OpenAPI and TypeScript

```bash
rume openapi export --out openapi.json
rume openapi ts --out client.ts
```

`export` writes OpenAPI v3.1; `ts` generates typed interfaces and a fetch client
from the project binary, or from a file with `--input openapi.json`.

## Code generation

```bash
rume generate handler users
rume generate model user
rume generate resource order
rume codegen --dry-run
```

`generate` scaffolds by kind (handler, model, service, resource, middleware).
`codegen --dry-run` shows barrel/registration changes before writing.

## Tasks and dev server

```bash
rume task list --json
rume task run <name>
rume dev --no-ui --no-migrate
```

`task run` executes app-registered tasks. `dev` watches source, config,
migrations, and `Cargo.toml`, serves a dashboard on `127.0.0.1:9400` unless
`--no-ui`, and runs migrations before first boot unless `--no-migrate`.

## MCP and AI tooling

```bash
rume mcp                              # project MCP over stdio
rume mcp --http 127.0.0.1:9401         # stateless Streamable HTTP
rume mcp --allow run-task             # opt into the mutating task tool
rume mcp --json                       # print the catalog and exit
rume docs:mcp --source .              # docs/source MCP over stdio
rume ai:context                       # compact project map
rume ai:rules --format cursor         # render one rule format
rume ai:rules --format all --out rules # write every format
rume ai:prompt "add a route" --include docs/guides/routing.md
```

- `rume mcp` is read-only by default; `--read-only` is explicit and conflicts
  with `--allow`. With `--http`, pass `--token` (or `RUME_MCP_TOKEN`), and add
  `--allow-remote` for a non-loopback bind. `--no-auth` is loopback-only.
- `rume docs:mcp` indexes a checkout; `--source` defaults to the current
  directory and `--version`/`--sha` label every response.
- `ai:rules` formats are `agents`, `claude`, `cursor`, `copilot`, and `all`
  (rules only). `ai:prompt --include` paths must stay under `docs/`; without
  `--include`, at most three pages are selected by keyword.

## Planned commands

These are planned (not yet shipped) and are not in the current CLI:

| Command | Status | Purpose |
|---|---|---|
| `rume skill install` | planned | Install this skill |

Do not rely on it until `rume --help` lists it.
