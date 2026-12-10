use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::snapshot::ProjectSnapshot;
use crate::tools::{RunTaskArgs, SqlCheckArgs};

/// Future returned by host-provided tools.
pub type HostFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Tools the host application implements outside the snapshot.
///
/// The CLI provides these because SQL linting, diagnostics, and task execution
/// live in `rume-cli`; the MCP server itself never shells out or touches the
/// disk. `run_task` is mutating and is only dispatched when the server was
/// explicitly configured to allow it.
pub trait HostTools: Send + Sync {
    /// Runs SQL validation and linting.
    fn sql_check<'a>(&'a self, args: &'a SqlCheckArgs) -> HostFuture<'a>;
    /// Collects project diagnostics.
    fn doctor(&self) -> HostFuture<'_>;
    /// Executes a registered application task.
    fn run_task<'a>(&'a self, args: &'a RunTaskArgs) -> HostFuture<'a> {
        let _ = args;
        Box::pin(async { Err("run_task is not supported by this host".to_string()) })
    }

    /// Whether this host can reload the project snapshot.
    fn supports_refresh_snapshot(&self) -> bool {
        false
    }

    /// Reloads the project snapshot from the application.
    fn refresh_snapshot(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<ProjectSnapshot, String>> + Send + '_>> {
        Box::pin(async { Err("refresh_snapshot is not supported by this host".to_string()) })
    }
}
