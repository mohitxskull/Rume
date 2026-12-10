---
title: Rume documentation
description: How the docs tree is organized, the frontmatter contract, and how the index and MCP consume it.
tags: [docs, meta, frontmatter, mcp]
crate: tooling
capability: documentation
version: 0.1
summary: This page is the maintainer guide for the docs tree. It defines the directory layout, the required YAML frontmatter fields, and the conventions that let the landing index and the docs MCP server discover and summarize pages.
---

# Rume documentation

Rume is pre-1.0 (`0.1.x`). Pages here describe the current repository state and
may change without notice. The code is the source of truth.

## Layout

```text
docs/
├── README.md                 # this file: tree + frontmatter contract
├── index.md                  # landing page
├── llms.txt                  # flat, curated index for LLM/agent consumers
├── getting-started/
│   ├── installation.md
│   ├── quick-start.md
│   └── project-structure.md
├── concepts/
│   ├── modules.md
│   ├── lifecycle.md
│   ├── configuration.md
│   └── errors.md
├── guides/
│   ├── routing.md
│   ├── middleware.md
│   ├── persistence.md
│   ├── data-models.md
│   ├── workflows.md
│   ├── broadcasting.md
│   ├── views.md
│   ├── packages.md
│   ├── runtime-and-services.md
│   ├── ops.md
│   ├── dev-dashboard.md
│   ├── mcp.md
│   ├── testing.md
│   ├── observability.md
│   ├── auth-and-security.md
│   ├── multi-tenancy.md
│   ├── outbox-and-jobs.md
│   ├── workflows-and-sagas.md
│   ├── realtime.md
│   └── enterprise-and-rpc.md
└── reference/
    ├── cli.md
    └── stability.md
```

## Frontmatter contract

Every Markdown content page starts with YAML frontmatter:

```yaml
---
title: Human-readable page title
description: One sentence describing the page.
tags: [routing, http, openapi]
crate: rume            # rume, a specific crate (rume-app), or tooling
capability: routing    # stable capability identifier
version: 0.1           # docs content version, not the crate version
summary: Two or three sentences written for an AI agent, no marketing.
---
```

| Field | Type | Rules |
|---|---|---|
| `title` | string | Required. Matches the page's `#` heading. |
| `description` | string | Required. One plain sentence. |
| `tags` | string[] | Required. Lowercase, kebab-case, no duplicates. |
| `crate` | string | Required. `rume`, an owning crate such as `rume-data`, or `tooling`. |
| `capability` | string | Required. Stable id such as `routing`, `persistence`, `cli`. |
| `version` | number | Required. Docs contract version; currently `0.1`. |
| `summary` | string | Required. 2–3 factual sentences for an agent; no marketing. |

## Conventions

- Pages are concise (~40–120 lines) with stable `##` headings.
- The page slug is the file path without `.md` (for example
  `guides/routing`); links are relative.
- Code fences are tagged `rust`, `bash`, or `toml`.
- Cross-link related pages instead of repeating content.
- No secrets and no absolute local paths.

## How consumers use the tree

- **`index.md`** is the hand-curated entry point: capabilities grouped into
  tables that link to canonical pages.
- **`llms.txt`** is the flat curated index: one line per page with a short
  description, intended for LLM and agent ingestion.
- **Docs MCP** parses each page's frontmatter, exposes the slug, title,
  description, tags, crate, capability, and summary as searchable metadata, and
  returns the Markdown body on fetch. Filters are driven by `tags`,
  `capability`, and `crate`; `summary` is what an agent sees before fetching a
  page.

Adding a page: create the Markdown file with valid frontmatter, add it to
`index.md` if it is a primary entry point, and add a line to `llms.txt`.
