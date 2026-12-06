//! Workflow errors and control flow.

use chrono::{DateTime, Utc};
use thiserror::Error;

/// Errors returned by workflows, steps, and the engine.
///
/// [`Error::Suspended`] is control flow, not failure: the engine catches it and
/// persists a sleeping run. User code should propagate it with `?` and never
/// swallow it.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum Error {
    /// The run is waiting until a wake time.
    #[error("workflow suspended until {wake_at:?}")]
    Suspended {
        /// When the run should advance again, if known.
        wake_at: Option<DateTime<Utc>>,
    },

    /// The workflow failed with a message.
    #[error("workflow failed: {0}")]
    Failed(String),

    /// A recorded step failed.
    #[error("step '{step}' failed: {message}")]
    Step {
        /// Step name.
        step: String,
        /// Recorded failure.
        message: String,
    },

    /// The workflow diverged from its recorded history.
    #[error("non-deterministic workflow: {0}")]
    NonDeterministic(String),

    /// The run was advanced as a different workflow type than it was started as.
    #[error("workflow type mismatch: run is '{expected}', advanced as '{actual}'")]
    WorkflowMismatch {
        /// Workflow name stored with the run.
        expected: String,
        /// Workflow type used for this advance.
        actual: String,
    },

    /// The backing store failed.
    #[error("workflow store error: {0}")]
    Store(String),

    /// Serialization or deserialization failed.
    #[error("workflow serialization error: {0}")]
    Serialization(String),
}

impl Error {
    /// Creates a workflow failure from any displayable error.
    pub fn msg(message: impl std::fmt::Display) -> Self {
        Self::Failed(message.to_string())
    }

    /// Creates a suspension.
    pub fn suspend(wake_at: Option<DateTime<Utc>>) -> Self {
        Self::Suspended { wake_at }
    }

    /// Whether this is suspension control flow.
    pub fn is_suspended(&self) -> bool {
        matches!(self, Self::Suspended { .. })
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Self::Serialization(err.to_string())
    }
}
