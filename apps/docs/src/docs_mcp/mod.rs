//! Documentation and source index plus the MCP server for the Rume docs site.
//!
//! [`DocsIndex`] builds one in-memory [`VersionIndex`] per served version from
//! repository checkouts: Markdown pages under `docs/` split into
//! heading-scoped sections, and text source files from a strict allowlist
//! (`src/`, `crates/`, `workbench/`, `extensions/`, `apps/`, `Cargo.toml`,
//! `README.md`, `SECURITY.md`, `docs/`). Never indexed: `.git`, `target`,
//! `plans`, `prompts`, `.agents`, `AGENTS.md`, `.env`, or any hidden path. Each
//! version root is canonicalized and allowlisted independently.
//!
//! [`DocsMcpServer`] exposes that index over the MCP subset a docs/source
//! agent needs: `initialize`, `ping`, `tools/list`, and `tools/call`, framed as
//! newline-delimited JSON-RPC 2.0. Every tool is read-only, every response is
//! bounded to 30 KB, and every response echoes the docs version and source
//! identifier.

mod cli;
mod error;
mod frontmatter;
mod index;
mod server;
mod stdio;
#[cfg(test)]
mod test_support;
mod tools;

pub use cli::{Command, McpOptions, parse, print_help};
pub use error::DocsError;
pub use index::{DocPage, DocsIndex, IndexConfig, VersionSource, doc_slug, slugify};
pub use server::{DocsMcpServer, HttpReply};
pub use stdio::run_stdio;
