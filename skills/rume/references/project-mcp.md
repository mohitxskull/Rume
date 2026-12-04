# Project MCP (local app inspection)

Status: **shipped**. `rume mcp` serves the current project over stdio by
default, or stateless Streamable HTTP with `--http`.

`rume mcp` is a local MCP server that exposes the application manifest. It
obtains the manifest through the same machinery as `rume inspect`; the app does
not need to serve HTTP.

## Start

```bash
rume mcp                              # stdio MCP server for the current project
rume mcp --http 127.0.0.1:9401         # stateless Streamable HTTP
rume mcp --read-only                  # explicit default; hides mutating tools
rume mcp --allow run-task             # opt into the mutating run_task tool
rume mcp --json                       # print the tool/resource catalog and exit
```

Configure it in your MCP client's project config. With `--http`:

- `POST /mcp` carries one JSON-RPC request or a batch; notifications return
  `202`.
- `GET /mcp` with `Accept: text/event-stream` returns a bounded SSE stream.
- `DELETE /mcp` is refused with `405`; the transport is stateless.
- Auth is a bearer token from `--token` or `RUME_MCP_TOKEN`. `--allow-remote`
  is required for a non-loopback bind; `--no-auth` is loopback-only and
  conflicts with a token.

## Resources

| URI | Contents |
|---|---|
| `rume://manifest` | Versioned, redacted application manifest |
| `rume://modules` | Module dependency graph with routes per module |
| `rume://routes` | Registered HTTP route registry |
| `rume://config` | Config keys, provenance, and redacted values |
| `rume://openapi` | OpenAPI v3.1 JSON, only when a spec was loaded |

## Tools

| Tool | Arguments | Use |
|---|---|---|
| `list_routes` | `method?, module?, path?` | Find routes by shape |
| `get_route` | `name` or `method`+`path` | Owning module, schema, detail |
| `module_graph` | `module?` | Nodes, edges, topological order |
| `openapi_export` | none | OpenAPI v3.1 spec (when loaded) |
| `sql_check` | `path?, dialect?, production?` | Lint findings for SQL |
| `doctor` | none | Project diagnostics report |
| `run_task` | `name` | Execute a task; only with `--allow run-task` |

The catalog is capability-negotiated: the server advertises only tools whose
prerequisites are configured. If a tool is missing, it is not available in this
project - fall back to the CLI.

## Prompts

`new-module`, `new-route`, `add-migration`, `write-test`, `debug-500`, and
`review-sql`. Each prompt validates typed arguments, embeds the relevant
manifest slice, and pairs it with Rume conventions.

## Permissions

- Read-only by default. `run_task` requires `--allow run-task`, writes a
  redacted audit line to stderr, and caps captured output at 32 KB.
- `--read-only` is the explicit default and conflicts with `--allow`.
- Config is redacted through the same path as `rume env check`. Secret values
  are never returned.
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
