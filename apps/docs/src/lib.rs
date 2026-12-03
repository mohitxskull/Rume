//! Documentation site for Rume, served by Rume.
//!
//! [`DocsSite`] reuses the shared [`rume_docs_mcp::DocsIndex`] for page lookup
//! and search, so the site and the docs MCP always agree. Markdown is rendered
//! by a small internal renderer that escapes all source HTML.

#![forbid(unsafe_code)]

mod markdown;
mod site;

pub use markdown::render_markdown;
pub use site::{DEFAULT_BASE_URL, DEFAULT_DOCS_VERSION, DocsSite, mount, router};
