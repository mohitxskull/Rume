//! Read-only documentation and source MCP server for Rume.
//!
//! [`DocsIndex`] builds an in-memory index from a repository checkout:
//! Markdown pages under `docs/` split into heading-scoped sections, and
//! text source files from a strict allowlist (`crates/`, `workbench/`,
//! `Cargo.toml`, `README.md`, `SECURITY.md`, `docs/`). Never indexed:
//! `.git`, `target`, `plans`, `prompts`, `.agents`, `AGENTS.md`, `.env`, or
//! any hidden path.
//!
//! [`DocsMcpServer`] exposes that index over the MCP subset a docs/source
//! agent needs: `initialize`, `ping`, `tools/list`, and `tools/call`, framed as
//! newline-delimited JSON-RPC 2.0. Every tool is read-only, every response is
//! bounded to 30 KB, and every response echoes the Rume version and source
//! identifier.

#![forbid(unsafe_code)]

mod error;
mod frontmatter;
mod index;
mod server;
mod stdio;
#[cfg(test)]
mod test_support;
mod tools;

pub use error::DocsError;
pub use index::{
    CrateNode, DEFAULT_SEARCH_LIMIT, DocPage, DocSection, DocsIndex, Frontmatter,
    MAX_CONTENT_BYTES, MAX_RESPONSE_BYTES, MAX_SEARCH_LIMIT, SOURCE_ALLOWLIST, SourceFile,
    doc_slug, slugify,
};
pub use server::{DocsMcpServer, HttpReply};
pub use stdio::{run_stdio, serve};
