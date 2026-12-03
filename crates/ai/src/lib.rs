//! Model Context Protocol (MCP) types and a read-only project server for Rume.
//!
//! `rume-ai` implements the subset of MCP a local project server needs:
//! JSON-RPC 2.0 framing, resources backed by the
//! [`rume_manifest::Manifest`], and read-only tools that answer questions about
//! routes, modules, OpenAPI, SQL, and diagnostics.
//!
//! It performs no I/O of its own: the CLI loads a [`ProjectSnapshot`] and owns
//! the stdio transport, so the server is testable without a running project.
//!
//! # Example
//!
//! ```
//! use rume_ai::{McpServer, ProjectSnapshot};
//! use rume_manifest::{ManifestBuilder, ProjectInfo};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let manifest = ManifestBuilder::new(ProjectInfo::new("demo"))
//!     .build()
//!     .expect("valid manifest");
//! let server = McpServer::new(ProjectSnapshot::new(manifest));
//! let response = server
//!     .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
//!     .await
//!     .expect("initialize returns a response");
//! assert!(response.contains("\"serverInfo\""));
//! # }
//! ```

#![forbid(unsafe_code)]

mod error;
mod protocol;
mod server;
mod snapshot;
mod tools;

pub use error::McpError;
pub use protocol::{
    Id, PROTOCOL_VERSION, Request, Response, RpcError, SUPPORTED_PROTOCOL_VERSIONS,
};
pub use server::{
    Catalog, HostFuture, HostTools, McpServer, ModuleEdge, ModuleGraph, ModuleNode, ResourceDef,
    ToolDef,
};
pub use snapshot::{ProjectSnapshot, redact_secrets};
pub use tools::{GetRouteArgs, ListRoutesArgs, ModuleGraphArgs, OpenApiExportArgs, SqlCheckArgs};
