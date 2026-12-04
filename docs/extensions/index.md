---
title: Extensions
description: Official crates built on top of Rume, maintained by the Rume team but outside the framework.
tags: [extensions, ecosystem, packages, docs-mcp, inertia, ui]
crate: tooling
capability: extensions
version: 0.1
summary: Extensions are first-party crates built on Rume rather than inside it. This section documents each official extension, starting with the docs/source MCP server that other projects can use with their own documentation trees.
---

# Extensions

Extensions are crates built **on top of** Rume. They are maintained by the
Rume team, but they are not part of the framework: the framework never depends
on them. Core lives in `crates/`; extensions live in `extensions/` and depend
on Rume through its public facade.

## Why a separate layer

- **A framework is not an ecosystem.** Inertia adapters, UI kits, and
  bundler integrations change faster than the framework and should not shape
  its API.
- **One-way dependencies.** `extensions/* → crates/*` is allowed;
  `crates/* → extensions/*` is not. The framework stays small and predictable.
- **Independent releases.** Framework crates release in lockstep; extensions
  can version on their own cadence against a `rume` semver range.

## Official extensions

| Extension | What it does | Docs |
| --- | --- | --- |
| `rume-docs-mcp` | Serves a documentation/source tree over MCP (stdio or HTTP) so agents can search and fetch docs. Usable by any Rume docs tree. | [Docs MCP](docs-mcp.md) |

Planned: `rume-inertia`, `rume-ui-shadcn`, `rume-ui-mantine`, `rume-vite`,
`rume-nextjs`.

## Writing an extension

Follow the contract in `extensions/README.md`: depend on Rume through the
facade, keep the dependency direction one-way, ship a README, a docs page, tests
against the public API, and publish-ready metadata.
