//! The workflow contract.

use std::future::Future;

use serde::{Serialize, de::DeserializeOwned};

use crate::{Error, Run};

/// A durable, replayable workflow.
///
/// Implementations are ordinary structs whose fields are the workflow input.
/// `run` is re-executed from the top on every advance; steps return recorded
/// results instead of executing again.
///
/// ```
/// use rume_workflow::{Error, Run, Workflow};
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// struct Greet {
///     name: String,
/// }
///
/// impl Workflow for Greet {
///     const NAME: &'static str = "demo.greet";
///     type Output = String;
///
///     async fn run(self, run: &Run) -> Result<String, Error> {
///         run.step("greet", async { Ok::<_, Error>(format!("hello {}", self.name)) })
///             .await
///     }
/// }
/// ```
pub trait Workflow: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// Stable identity persisted with the run.
    ///
    /// Renaming this orphans in-flight runs.
    const NAME: &'static str;

    /// Serialized result type.
    type Output: Serialize + DeserializeOwned + Send + Sync + 'static;

    /// Executes the workflow.
    fn run(self, run: &Run) -> impl Future<Output = Result<Self::Output, Error>> + Send;
}
