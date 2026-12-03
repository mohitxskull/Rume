# Project MCP (local app inspection)

Status: **planned (not yet shipped)**. `rume mcp` is not in the current CLI;
use the CLI recipes until it ships.

`rume mcp` is a local, read-only-by-default MCP server that exposes the running
application's manifest. It obtains the manifest through `rume inspect --json`;
the app does not need to serve HTTP.

## Start

```bash
rume mcp                          # stdio MCP server for the current project
rume mcp --http 127.0.0.1:9401     # loopback Streamable HTTP (optional)
rume mcp --read-only              # explicit default
rume mcp --allow <tool>           # opt into one mutating tool
rume mcp --json                  # print the tool/resource catalog and exit
```

Configure it in your MCP client's project config. The HTTP transport binds
loopback only and requires a bearer token.

## Resources (planned)

| URI | Contents |
|---|---|
| `rume://manifest` | Full manifest |
| `rume://modules` | Module DAG, dependencies, routes per module |
| `rume://routes` | Route registry |
| `rume://openapi` | OpenAPI v3.1 JSON |
| `rume://config` | Redacted config schema and sources |
| `rume://migrations` | Migration list and dialect |
| `rume://tasks` | Registered tasks |
| `rume://jobs` | Job names and queues |
| `rume://events` | Event types and subscribers |
| `rume://workflows` | Workflow names and steps |
| `rume://channels` | Realtime channels and visibility |

## Tools (planned)

| Tool | Arguments | Use |
|---|---|---|
| `list_routes` | `method?, module?, path?` | Find routes by shape |
| `get_route` | `name` or `method+path` | Handler module, schema, detail |
| `module_graph` | `module?` | Nodes, edges, topological order |
| `openapi_export` | `format: json` | OpenAPI v3.1 spec |
| `typescript_client` | `realtime?: bool` | Generated TypeScript client |
| `sql_check` | `path?, dialect?, production?` | Lint findings for SQL |
| `config_explain` | `key` | Source and redacted value |
| `doctor` | none | Diagnostics report |

The catalog is capability-negotiated: the server advertises only tools whose
prerequisites are configured. If a tool is missing, it is not available in this
project - fall back to the CLI.

## Permissions

- Read-only by default. Mutating tools require `--allow <tool>` per tool, log an
  audit line, and refuse to run when the ops surface is not configured.
- Config is redacted through the same path as `rume env check`. Secret values
  are never returned.
- Live traces are available only when a dev server exposes them.
- No shell, no filesystem writes, no arbitrary SQL.

## If it is unavailable

Use the CLI, which reads the same manifest:

```bash
rume inspect --section routes --compact
rume list:routes --json
rume config explain database.url
rume sql:check --migrations
rume doctor
```
