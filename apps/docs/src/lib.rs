//! Documentation site for Rume, served by Rume.
//!
//! [`DocsSite`] owns the shared [`DocsIndex`] used for page lookup, search, and
//! the MCP transports, so the site and the docs MCP always agree. The index
//! reads Markdown pages under `docs/` and text source files from a strict
//! allowlist; [`DocsMcpServer`] serves it over HTTP and stdio. Markdown is
//! rendered by a small internal renderer that escapes all source HTML.

#![forbid(unsafe_code)]

mod cli;
mod config;
mod error;
mod frontmatter;
mod index;
mod markdown;
mod server;
mod site;
mod stdio;
#[cfg(test)]
mod test_support;
mod tools;

pub use cli::{Command, McpOptions, parse as parse_args, print_help};
pub use config::DocsConfig;
pub use error::DocsError;
pub use index::{DocPage, DocsIndex, IndexConfig, VersionSource, doc_slug, slugify};
pub use markdown::render_markdown;
pub use server::{DocsMcpServer, HttpReply};
pub use site::{DEFAULT_BASE_URL, DEFAULT_DOCS_VERSION, DocsSite, mount, router};
pub use stdio::run_stdio;
