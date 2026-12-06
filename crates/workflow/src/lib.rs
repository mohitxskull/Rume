//! Durable, replayable workflows for Rume.
//!
//! A workflow is an ordinary Rust async function whose side effects are wrapped
//! in recorded steps. The engine persists each step's result; on the next
//! advance it replays the function from the top and returns recorded results
//! instead of executing them again. Sleeps suspend the run until their wake
//! time, so a workflow can span days without holding a worker.
//!
//! # Example
//!
//! ```
//! use std::time::Duration;
//!
//! use rume_workflow::{Engine, Error, InMemoryStore, Run, Workflow};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! struct Onboard {
//!     user_id: u64,
//! }
//!
//! impl Workflow for Onboard {
//!     const NAME: &'static str = "users.onboard";
//!     type Output = String;
//!
//!     async fn run(self, run: &Run) -> Result<String, Error> {
//!         let email = run
//!             .step("send welcome", async {
//!                 Ok::<_, Error>(format!("welcome-{}@example.com", self.user_id))
//!             })
//!             .await?;
//!
//!         run.sleep(Duration::from_secs(60)).await?;
//!
//!         let tips = run
//!             .step("send tips", async { Ok::<_, Error>(format!("tips-{email}")) })
//!             .await?;
//!
//!         Ok(tips)
//!     }
//! }
//!
//! # async fn example() {
//! let engine = Engine::new(InMemoryStore::new());
//! let id = engine.start(&Onboard { user_id: 7 }).await.unwrap();
//! let first = engine.advance::<Onboard>(&id).await.unwrap();
//! assert!(matches!(first, rume_workflow::Advance::Suspended { .. }));
//! # }
//! ```
//!
//! # Determinism rules
//!
//! 1. All I/O happens inside steps.
//! 2. Branch only on workflow input and recorded step/sleep results.
//! 3. Read time through [`Run::now`], never `Utc::now` directly.
//! 4. Keep step names unique within a run.
//! 5. Do not nest steps or sleep inside a step.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod engine;
mod entry;
mod error;
pub mod lease;
mod recovery;
mod run;
pub mod saga;
mod sql;
mod store;
mod worker;
mod workflow;

pub use engine::{Advance, DEFAULT_ADVANCE_LEASE, Engine};
pub use entry::{Entry, StepStatus};
pub use error::Error;
pub use lease::{LeaseHeartbeatGuard, LeaseRenewer, run_cancellable};
pub use recovery::{
    DEFAULT_RECOVERY_INTERVAL, DEFAULT_RECOVERY_LEASE, DEFAULT_RECOVERY_LIMIT, RecoveryReport,
    WorkflowRecovery,
};
pub use run::{Run, StepBuilder};
pub use sql::{
    SqlWorkflowStore, WORKFLOW_LEASE_MIGRATION_ID, WORKFLOW_MIGRATION_ID,
    migrations as workflow_migrations, migrator as workflow_migrator,
};
pub use store::{
    BoxFuture, Commit, InMemoryStore, NewRun, RunFilter, RunId, RunRecord, RunStatus, Store,
    StoreError,
};
pub use worker::{
    AdvanceJob, AdvanceOutcome, QueueScheduler, WorkflowRegistry, WorkflowScheduler, WorkflowWorker,
};
pub use workflow::Workflow;

/// Convenience result alias.
pub type Result<T> = std::result::Result<T, Error>;
