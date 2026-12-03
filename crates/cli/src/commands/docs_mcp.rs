//! `rume docs:mcp`: the docs/source MCP server over stdio.
//!
//! Builds a [`DocsIndex`] from a repository checkout (the current directory by
//! default) and serves it with the same loop as the `rume-docs-mcp` binary.
//! stdout carries protocol messages only; diagnostics go to stderr.

use std::path::PathBuf;

use rume_docs_mcp::{DocsIndex, DocsMcpServer};

/// Runs the docs MCP until stdin closes.
pub async fn run(source: Option<PathBuf>, version: Option<String>, sha: Option<String>) {
    let source = source.unwrap_or_else(|| PathBuf::from("."));
    let version = version
        .or_else(|| std::env::var("RUME_DOCS_VERSION").ok())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let sha = sha
        .or_else(|| std::env::var("RUME_DOCS_SHA").ok())
        .unwrap_or_else(|| "unknown".to_string());

    let index = match DocsIndex::build(&source, version, sha) {
        Ok(index) => index,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    };

    let server = DocsMcpServer::new(index);
    rume_docs_mcp::run_stdio(&server).await;
}
