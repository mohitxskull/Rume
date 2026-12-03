---
title: MCP servers
description: The local project MCP, the docs/source MCP, and the installable Rume skill.
tags: [mcp, ai, cli, docs, tooling, skill]
crate: tooling
capability: mcp
version: 0.1
summary: The rume CLI ships two read-only MCP servers over stdio. rume mcp exposes a project's manifest, routes, modules, config, OpenAPI, SQL linting, and diagnostics; rume docs:mcp indexes documentation and allowlisted source. The rume skill packages guidance and references for agents.
---

# MCP servers

Both servers speak newline-delimited JSON-RPC 2.0 over stdio and are read-only.
stdout carries protocol messages only; diagnostics go to stderr.

## Project MCP: `rume mcp`

```bash
rume mcp [--bin <name>] [--no-openapi] [--json]
```

The server loads the project manifest through the same machinery as
`rume inspect`, optionally attaches the OpenAPI spec and redacted
configuration, and serves until stdin closes. `--json` prints the
tool/resource catalog and exits; `--no-openapi` skips loading the spec (which
avoids a second application boot).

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
The catalog is capability-negotiated: if a tool is missing, its prerequisite is
not configured.

## Docs/source MCP: `rume docs:mcp`

```bash
rume docs:mcp [--source <repo-root>] [--version <ver>] [--sha <sha>]
```

Indexes the docs tree and allowlisted source from `--source` (default the
current directory). `--version` defaults to `RUME_DOCS_VERSION` or the CLI
version; `--sha` defaults to `RUME_DOCS_SHA` or `unknown`. Every response is
bounded to 30 KB and carries the version and source SHA.

Tools: `search_docs`, `read_doc`, `list_docs`, `grep_docs`, `search_source`,
`read_source`, `list_source`, `grep_source`, `crate_map`, and `explain_error`.
`read_doc` supports heading scoping and pagination; source tools only read
allowlisted repository files.

The standalone `rume-docs-mcp` binary serves the same tools and additionally
accepts `--json` and a multi-version `RUME_DOCS_VERSIONS` list of
`label=path` entries.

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

Shipped: the `rume mcp` and `rume docs:mcp` stdio servers, the
`rume-docs-mcp` binary, and the `rume` skill directory.

Planned (documented in the skill references, not implemented in this
repository): a hosted public docs MCP at `https://rume.dev/docs/mcp` (final host
may change), HTTP transport for the project MCP, mutating project tools behind
`--allow`, and `rume skill install` / `rume ai:rules`. The project catalog
deliberately excludes mutating tools such as `run_task`, `dlq_replay`,
`workflow_retry`, and `workflow_cancel`.

## Related

- [CLI reference](../reference/cli.md)
- [Workflows](workflows.md)
- [Ops surface](ops.md)
