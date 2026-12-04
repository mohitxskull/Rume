//! The read-only MCP server over a [`ProjectSnapshot`](crate::ProjectSnapshot).

mod catalog;
mod graph;
mod host;
mod mcp;
mod mutation;
mod util;

#[cfg(test)]
mod tests;

pub use catalog::{Catalog, ResourceDef, ToolDef};
pub use graph::{ModuleEdge, ModuleGraph, ModuleNode};
pub use host::{HostFuture, HostTools};
pub use mcp::McpServer;
pub use mutation::{Mutation, MutationPolicy};
