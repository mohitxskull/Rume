use serde::{Deserialize, Serialize};

/// Unique identifier for a [`JobBatch`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BatchId(pub String);

/// Lifecycle status of a [`JobBatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    /// Batch is actively executing jobs.
    Running,
    /// All jobs in the batch completed without failure.
    Completed,
    /// At least one job in the batch failed/dead-lettered.
    Failed,
    /// Batch was explicitly cancelled.
    Cancelled,
}

/// Persisted state of a job batch and its optional completion callbacks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobBatch {
    /// Unique batch identifier.
    pub id: BatchId,
    /// Human-readable batch name.
    pub name: String,
    /// Total number of jobs in the batch.
    pub total_jobs: u32,
    /// Remaining pending jobs.
    pub pending_jobs: u32,
    /// Number of successfully completed jobs.
    pub completed_jobs: u32,
    /// Number of failed jobs.
    pub failed_jobs: u32,
    /// Current lifecycle status.
    pub status: BatchStatus,
    /// Optional callback job name invoked only when all jobs succeed.
    pub then_job_name: Option<String>,
    /// Serialized payload for `then` callback job.
    pub then_job_payload: Option<Vec<u8>>,
    /// Optional callback job name invoked when the batch reaches any terminal state.
    pub finally_job_name: Option<String>,
    /// Serialized payload for `finally` callback job.
    pub finally_job_payload: Option<Vec<u8>>,
    /// Whether the `then` callback has already been claimed/dispatched.
    pub then_dispatched: bool,
    /// Whether the `finally` callback has already been claimed/dispatched.
    pub finally_dispatched: bool,
}
