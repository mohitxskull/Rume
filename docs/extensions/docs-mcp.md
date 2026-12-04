---
title: Docs MCP
description: The standalone rume-docs-mcp extension that serves any documentation tree to agents over MCP.
tags: [extensions, docs-mcp, mcp, agents, documentation]
crate: rume-docs-mcp
capability: docs-mcp
version: 0.1
summary: rume-docs-mcp indexes a documentation and source tree and exposes it over the Model Context Protocol on stdio. It is an extension built on Rume, usable by any project with a docs directory, and supports multi-version indexes through RUME_DOCS_VERSIONS.
---

# Docs MCP

`rume-docs-mcp` is an extension: it is built on Rume, not part of the
framework. It indexes a documentation tree (plus allowlisted source files) and
serves it to agents over the Model Context Protocol on stdio. It is usable by
any project with a `docs/` directory, not only by Rume itself.

## Run it

```bash
rume-docs-mcp --source <repo-root> --version <label> --sha <git-sha>
```

| Flag | Meaning |
| --- | --- |
| `-s, --source <path>` | Repository root to index (default `.`). |
| `--version <label>` | Version label used in responses. |
| `--sha <sha>` | Source SHA used in responses. |
| `--allow-source <path>` | Top-level path the source tools may read (repeatable; replaces the default allowlist). |
| `--no-source` | Index documentation only. |
| `--json` | Print the tool catalog and exit instead of serving. |

The same knobs are available when embedding the library through
`IndexConfig` (`docs_only`, `with_sources`, `source_allowlist`) and
`DocsIndex::build_with_config` / `DocsIndex::from_versions_with_config`.

## Multi-version docs

Set `RUME_DOCS_VERSIONS` to a comma-separated `label=path` list to serve several
checkouts from one process:

```bash
RUME_DOCS_VERSIONS="v0.1=/checkouts/rume-0.1,main=/checkouts/rume-main" rume-docs-mcp
```

The first entry is the default version. `--source` is ignored when
`RUME_DOCS_VERSIONS` is set; paths are used as given.

## Tools

`search_docs`, `read_doc`, `list_docs`, `grep_docs`, `search_source`,
`read_source`, `list_source`, `grep_source`, `crate_map`, and `explain_error`.

`read_doc` supports heading scoping and pagination. Source tools only read
allowlisted repository files, and every response is bounded (30 KB) and
carries the version and source SHA.

## Frontmatter

Pages are indexed from their YAML frontmatter: `title`, `description`, `tags`,
`crate`, `capability`, `version`, and `summary`. The summary is what an agent
sees before fetching a page, so keep it factual.

## Related

- [MCP servers](../../guides/mcp.md) for the project MCP and the AI tooling
  commands.
- [Extensions](index.md)
