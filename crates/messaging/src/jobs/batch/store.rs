use std::fmt::Debug;

use crate::jobs::error::JobError;
use crate::jobs::job::BoxFuture;

use super::types::{BatchId, JobBatch};

/// Persistence contract for tracking job batch progress and terminal callbacks.
pub trait BatchStore: Debug + Send + Sync + 'static {
    /// Creates and persists a new batch record.
    fn create_batch(&self, batch: JobBatch) -> BoxFuture<'_, Result<JobBatch, JobError>>;

    /// Creates a batch record inside an existing transaction.
    fn create_batch_tx<'a>(
        &'a self,
        tx: &'a mut dyn rume_data::persistence::DatabaseTransaction,
        batch: JobBatch,
    ) -> BoxFuture<'a, Result<JobBatch, JobError>> {
        let _ = (tx, batch);
        Box::pin(async { Err(JobError::Unsupported("create_batch_tx".into())) })
    }

    /// Loads a batch record by ID.
    fn load_batch(&self, id: &BatchId) -> BoxFuture<'_, Result<Option<JobBatch>, JobError>>;

    /// Idempotently records a successful completion for `(batch_id, job_id)` so duplicate
    /// redeliveries of the same job never decrement `pending_jobs` more than once (`RC-14`).
    fn record_job_success(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>>;

    /// Idempotently records a failure for `(batch_id, job_id)` so duplicate redeliveries of
    /// the same job never decrement `pending_jobs` more than once (`RC-14`).
    fn record_job_failure(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>>;

    /// Atomically claims the right to dispatch the `then` callback (`true` on first claim).
    fn try_claim_then(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>>;

    /// Releases a previously claimed `then` callback lock after a failed dispatch attempt.
    fn release_then_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>>;

    /// Atomically claims the right to dispatch the `finally` callback (`true` on first claim).
    fn try_claim_finally(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>>;

    /// Releases a previously claimed `finally` callback lock after a failed dispatch attempt.
    fn release_finally_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>>;

    /// Marks a running batch as cancelled.
    fn cancel(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>>;
}
