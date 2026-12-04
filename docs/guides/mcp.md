---
title: MCP servers
description: The local project MCP (stdio and HTTP), the docs/source MCP, AI prompt commands, and the installable Rume skill.
tags: [mcp, ai, cli, docs, tooling, skill, http]
crate: tooling
capability: mcp
version: 0.1
summary: The rume CLI ships the project MCP server. rume mcp exposes a project's manifest, routes, modules, config, OpenAPI, SQL linting, diagnostics, and prompts over stdio or stateless Streamable HTTP; the separate rume-docs-mcp extension indexes documentation and allowlisted source. The CLI also renders agent rules, context, and prompts, and the rume skill packages guidance for agents.
---

# MCP servers

Both servers speak JSON-RPC 2.0 and are read-only by default. The project
server uses newline-delimited stdio by default, or the stateless Streamable
HTTP transport with `--http`; the docs server is stdio-only. stdout carries
protocol messages only; diagnostics go to stderr.

## Project MCP: `rume mcp`

```bash
rume mcp [--bin <name>] [--no-openapi] [--json] \
  [--read-only | --allow run-task]
rume mcp --http [ADDR] [--token <token>] [--allow-remote] [--no-auth]
```

The server loads the project manifest through the same machinery as
`rume inspect`, optionally attaches the OpenAPI spec and redacted
configuration, and serves until stdin closes (or until the HTTP server is
stopped). `--json` prints the tool/resource catalog and exits; `--no-openapi`
skips loading the spec (which avoids a second application boot).

- `--read-only` is the explicit default and hides mutating tools; it conflicts
  with `--allow`.
- `--allow run-task` (alias `run_task`, repeatable) opts into the mutating
  `run_task` tool. Every call writes a redacted audit line to stderr, and task
  output is capped at 32 KB.
- `--http [ADDR]` serves the stateless Streamable HTTP transport instead of
  stdio; the address defaults to `127.0.0.1:9401`.
- `--token <token>` sets the HTTP bearer token (defaults to
  `RUME_MCP_TOKEN`). `--allow-remote` is required to bind a non-loopback
  address. `--no-auth` disables bearer auth and is accepted only for a
  loopback bind; it conflicts with `--token`.

Resources:

| URI | Contents |
|---|---|
| `rume://manifest` | Versioned, redacted application manifest. |
| `rume://modules` | Module dependency graph with routes per module. |
| `rume://routes` | Registered HTTP route registry. |
| `rume://config` | Configuration keys, provenance, and redacted values. |
| `rume://openapi` | OpenAPI v3.1 JSON, only when a spec was loaded. |

Tools: `list_routes` (`method`, `module`, `path`), `get_route` (`name` or
`method` + `path`), `module_graph` (optional `module`), `openapi_export` (when a
spec was loaded), `sql_check` (`path`, `dialect`, `production`), and `doctor`.
`run_task` (`name`) appears only with `--allow run-task`. The catalog is
capability-negotiated: if a tool is missing, its prerequisite is not
configured.

Prompts: `new-module`, `new-route`, `add-migration`, `write-test`,
`debug-500`, and `review-sql`. Each prompt validates its typed arguments and
embeds the relevant manifest slice plus Rume conventions.

### HTTP transport

With `--http`, the endpoint is `POST /mcp`:

- `POST /mcp` accepts one JSON-RPC request or a batch. Notifications return
  `202 Accepted`; malformed JSON returns a JSON-RPC `-32700` error.
- `GET /mcp` with `Accept: text/event-stream` returns a bounded SSE stream with
  keep-alive comments.
- `DELETE /mcp` is refused with `405 Method Not Allowed`. The transport is
  stateless: no session id is issued or retained.

Every request is authenticated with a bearer token unless `--no-auth` was
passed on a loopback bind. Non-loopback binds require both `--allow-remote`
and a token.

## Docs/source MCP: `rume-docs-mcp`

```bash
rume-docs-mcp [--source <repo-root>] [--version <ver>] [--sha <sha>] [--json]
```

The docs/source MCP server is the `rume-docs-mcp` extension binary, not a
framework CLI command. It indexes the docs tree and allowlisted source from
`--source` (default the current directory). `--version` defaults to
`RUME_DOCS_VERSION`; `--sha` defaults to `RUME_DOCS_SHA` or `unknown`, and
`RUME_DOCS_VERSIONS` serves multiple checkouts. See
[Extensions → Docs MCP](../extensions/docs-mcp.md) for the full reference.

Tools: `search_docs`, `read_doc`, `list_docs`, `grep_docs`, `search_source`,
`read_source`, `list_source`, `grep_source`, `crate_map`, and `explain_error`.
`read_doc` supports heading scoping and pagination; source tools only read
allowlisted repository files.

The `rume-docs-mcp` binary accepts `--json` and a multi-version
`RUME_DOCS_VERSIONS` list of `label=path` entries.

## AI tooling: `rume ai:*`

```bash
rume ai:rules [--format agents|claude|cursor|copilot|all] [--out <dir>]
rume ai:context [--json]
rume ai:prompt "<request>" [--format <format>] [--include <doc>]...
```

- `ai:rules` renders agent rule files from the manifest. Formats write
  `AGENTS.md`, `CLAUDE.md`, `rume.mdc`, and `copilot-instructions.md`;
  `--out` writes one file per selected format instead of printing.
- `ai:context` prints the compact project context (identity, modules, routes,
  config keys, tasks, jobs, events, capabilities); `--json` emits the same
  manifest slice as JSON.
- `ai:prompt` assembles a request, project context, Rume conventions, and
  documentation. `--include` paths must stay under `docs/`; without it, the
  request keywords select at most three pages.

## Installable skill

`skills/rume/` contains `SKILL.md` plus references for the docs MCP, project
MCP, and CLI recipes. Install the whole directory, not just `SKILL.md`:

| Agent layout | Install path |
|---|---|
| Agents that read `.agents/skills/` | `.agents/skills/rume/` |
| Claude Code | `.claude/skills/rume/` |
| Cursor | A rule pointing at `SKILL.md` |

Prefer a project-local install so the skill matches the project's Rume version.

## Shipped vs planned

Shipped: the `rume mcp` stdio and HTTP transports, the `rume-docs-mcp` docs
MCP extension, `rume ai:rules`, `rume ai:context`, `rume ai:prompt`, and the
`rume` skill directory.

Planned (not implemented in this repository): a hosted public docs MCP at
`https://rume.dev/docs/mcp` (final host may change), per-version site content,
`rume skill install`, and mutating project tools beyond `run_task`. The project
catalog deliberately excludes mutating tools such as `dlq_replay`,
`workflow_retry`, and `workflow_cancel`.

## Related

- [CLI reference](../reference/cli.md)
- [Workflows](workflows.md)
- [Ops surface](ops.md)
