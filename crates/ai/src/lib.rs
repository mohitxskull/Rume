//! Model Context Protocol (MCP) types and a project server for Rume.
//!
//! `rume-ai` implements the subset of MCP a local project server needs:
//! JSON-RPC 2.0 framing, resources backed by the
//! [`rume_manifest::Manifest`], prompt templates for common Rume workflows, and
//! tools that answer questions about routes, modules, OpenAPI, SQL, and
//! diagnostics. Mutating tools are opt-in through [`MutationPolicy`]; the
//! default is read-only.
//!
//! It also renders the `rume ai:*` documents: editor rules ([`render_rules`]),
//! compact project context ([`render_context`]), and assembled prompts
//! ([`render_prompt`], [`rank_docs`]).
//!
//! It performs no I/O of its own: the CLI loads a [`ProjectSnapshot`], reads
//! documentation files, and owns the stdio transport, so the server and the
//! renderers are testable without a running project.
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

mod context;
mod error;
mod prompt;
mod prompts;
mod protocol;
mod rules;
mod server;
mod snapshot;
mod tools;

pub use context::{context_json, render_context};
pub use error::McpError;
pub use prompt::{MAX_AUTO_DOCS, rank_docs, render_prompt};
pub use prompts::{PromptArgument, PromptDef};
pub use protocol::{
    Id, PROTOCOL_VERSION, Request, Response, RpcError, SUPPORTED_PROTOCOL_VERSIONS,
};
pub use rules::{RuleFormat, render_rules};
pub use server::{
    Catalog, HostFuture, HostTools, McpServer, ModuleEdge, ModuleGraph, ModuleNode, Mutation,
    MutationPolicy, ResourceDef, ToolDef,
};
pub use snapshot::{ProjectSnapshot, redact_secrets};
pub use tools::{
    GetRouteArgs, ListRoutesArgs, ModuleGraphArgs, OpenApiExportArgs, RunTaskArgs, SqlCheckArgs,
};
