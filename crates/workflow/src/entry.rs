//! Recorded workflow entries.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Status of a recorded step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// The step returned successfully and its output is stored.
    Completed,
    /// The step returned an error, stored for identical replay.
    Failed,
}

/// One persisted journal entry.
///
/// Entries are the workflow's history. Replay matches them by key: steps by
/// name, sleeps by their sequence number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    /// A recorded step.
    Step {
        /// Unique name within the run.
        name: String,
        /// Completion status.
        status: StepStatus,
        /// JSON-encoded output when completed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<Vec<u8>>,
        /// Rendered error when failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A recorded sleep.
    Sleep {
        /// 1-based sequence number within the run.
        index: u32,
        /// When the sleep ends.
        wake_at: DateTime<Utc>,
    },
}

impl Entry {
    /// A completed step.
    pub fn completed_step(name: impl Into<String>, output: Vec<u8>) -> Self {
        Self::Step {
            name: name.into(),
            status: StepStatus::Completed,
            output: Some(output),
            error: None,
        }
    }

    /// A failed step.
    pub fn failed_step(name: impl Into<String>, error: impl Into<String>) -> Self {
        Self::Step {
            name: name.into(),
            status: StepStatus::Failed,
            output: None,
            error: Some(error.into()),
        }
    }

    /// A sleep.
    pub fn sleep(index: u32, wake_at: DateTime<Utc>) -> Self {
        Self::Sleep { index, wake_at }
    }

    /// Stable replay key.
    pub fn key(&self) -> String {
        match self {
            Self::Step { name, .. } => format!("step:{name}"),
            Self::Sleep { index, .. } => format!("sleep:{index}"),
        }
    }
}
