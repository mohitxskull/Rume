# Docs MCP (documentation and source)

Status: **shipped locally** by the docs application (`rume-docs mcp` for stdio, and
`/docs/mcp` over HTTP). The hosted public endpoint at `https://rume.dev/docs/mcp` is
**planned** (not yet shipped).

`rume-docs mcp` indexes the docs tree and allowlisted source from a checkout
and serves them over stdio; the docs site serves the same MCP over HTTP. The
planned hosted server would be remote MCP over Streamable HTTP at
`https://rume.dev/docs/mcp` (final host may change): stateless, read-only,
rate-limited, serving Rume documentation and source version-matched to a
released tag.

## When to use it

Use it for framework questions:

- Does this API exist, and what is its signature?
- Which crate implements this behavior?
- Show me the source of a symbol.
- Why did this compiler error happen?

Do not use it for questions about your own app. It cannot see your project; use
the project MCP (`references/project-mcp.md`).

## Version matching

- Pass `version` from `Cargo.lock` when known:

  ```bash
  grep -A1 '^name = "rume"$' Cargo.lock
  ```

- Default: latest stable. Every response echoes the version and git SHA used.
- Unknown version: the server returns a structured error listing available
  versions; choose one and retry.
- Contributors/offline: `rume-docs mcp --source .` serves the working checkout
  (`--version` and `--sha` label the responses). It also indexes multiple
  versions from `RUME_DOCS_VERSIONS` (`label=path,...`).

## Tools

| Tool | Arguments | Returns |
|---|---|---|
| `search_docs` | `query, version?, limit?` | Ranked doc sections with title, heading, path, snippet |
| `read_doc` | `path, heading?, page?` | One page or heading-scoped Markdown |
| `list_docs` | `prefix?` | Doc slugs, optionally under a prefix |
| `grep_docs` | `pattern, paths?, context?` | Matching lines with surrounding context |
| `search_source` | `query, crate?, version?` | Ranked source hits with paths and line numbers |
| `read_source` | `path, start?, end?` | A line-numbered source range |
| `list_source` | `prefix?` | Allowed source paths under a prefix |
| `grep_source` | `pattern, paths?, context?` | Matching source lines with context |
| `crate_map` | none | Workspace crate DAG with one-line crate purposes |
| `explain_error` | `message, version?` | Docs, compiler-style help, and source for one error |

`explain_error` searches docs, compiler help text, and source in one call.
`crate_map` answers "which crate owns this?" before you search.

## Reading strategy

1. Start broad but cheap: `search_docs` or `search_source` with a small `limit`
   (5-10).
2. Read one section or line range: `read_doc(path, heading)` or
   `read_source(path, start, end)`.
3. Use `grep_docs`/`grep_source` only when you know the identifier and want
   surrounding `context`.
4. When a result is truncated, continue with the returned pagination token
   instead of re-querying.
5. Cite the canonical docs URL or `crates/...:line` from the result.

## Bounds

- 30 KB response cap. Large results are truncated with `truncated: true` and a
  pagination token.
- Source results carry line numbers.
- Responses are deterministic for the same query and version.
- Errors are structured JSON-RPC errors with a `help` field.

## Content and privacy

- Source allowlist: `src/`, `crates/`, `apps/`, `extensions/`, `workbench/`,
  `Cargo.toml`, `README.md`, `SECURITY.md`, and published docs. Never indexed:
  `.git`, `target`, `prompts`, `.agents`, local `AGENTS.md`, `.env`, or secrets.
- Send only framework queries: public API names, crate names, doc slugs, and
  error messages. Never send project source, config values, SQL, traces, or
  customer data.
- Strip local paths, usernames, and tokens from error messages before sending.
- Read-only: no shell, no writes, no arbitrary paths.
