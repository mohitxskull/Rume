# Rume extensions

Extensions are crates built **on top of** Rume. They are maintained by the Rume
team, but they are not part of the framework: `crates/` must never depend on
anything in this tree.

## Contract

An extension:

1. **Depends on Rume through the facade.** Use `rume` (or a public `rume-*`
   crate) as a normal dependency. Never reach into private framework internals.
2. **Is one-way.** `extensions/* → crates/*` is allowed; `crates/* →
   extensions/*` is not.
3. **Owns its docs.** Every extension ships a README and a page under
   `docs/extensions/`, linked from the docs index.
4. **Owns its tests and example.** Extensions are tested against the public
   facade alone, which proves they do not secretly rely on internals.
5. **Is publish-ready.** Description, license, repository, keywords, and a
   `rume = "0.x"` dependency range when published independently.
6. **Versions independently.** Framework crates release in lockstep; extensions
   may release on their own cadence once public.

## Current extensions

| Crate | Purpose |
| --- | --- |
| `rume-docs-mcp` | Documentation/source MCP server usable by any Rume docs tree. |

Planned: `rume-inertia`, `rume-ui-shadcn`, `rume-ui-mantine`, `rume-vite`,
`rume-nextjs`.

## Adding an extension

```text
extensions/<name>/
  Cargo.toml
  README.md
  src/
  tests/
```

Add it to the workspace `members`, document it in `docs/extensions/<name>.md`,
and keep the dependency direction one-way.
