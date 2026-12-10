use std::collections::HashMap;
use std::sync::Mutex;

use crate::jobs::error::JobError;
use crate::jobs::job::BoxFuture;

use super::store::BatchStore;
use super::types::{BatchId, BatchStatus, JobBatch};

/// In-memory [`BatchStore`] for hermetic tests and single-node deployments.
#[derive(Debug, Default)]
pub struct InMemoryBatchStore {
    pub(super) batches: Mutex<HashMap<BatchId, JobBatch>>,
    outcomes: Mutex<HashMap<(BatchId, String), &'static str>>,
}

impl InMemoryBatchStore {
    /// Creates a new empty in-memory batch store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl BatchStore for InMemoryBatchStore {
    fn create_batch(&self, batch: JobBatch) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.contains_key(&batch.id) {
                return Err(JobError::Fatal(format!(
                    "batch {} already exists",
                    batch.id.0
                )));
            }
            guard.insert(batch.id.clone(), batch.clone());
            Ok(batch)
        })
    }

    fn load_batch(&self, id: &BatchId) -> BoxFuture<'_, Result<Option<JobBatch>, JobError>> {
        let id = id.clone();
        Box::pin(async move {
            let guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(guard.get(&id).cloned())
        })
    }

    fn record_job_success(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        let id = id.clone();
        let job_id = job_id.to_string();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let batch = guard
                .get_mut(&id)
                .ok_or_else(|| JobError::Fatal(format!("batch {} not found", id.0)))?;
            let mut outcomes = self
                .outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if outcomes.contains_key(&(id.clone(), job_id.clone())) {
                return Ok(batch.clone());
            }
            outcomes.insert((id, job_id), "success");
            batch.completed_jobs = batch.completed_jobs.saturating_add(1);
            batch.pending_jobs = batch.pending_jobs.saturating_sub(1);
            if batch.status != BatchStatus::Cancelled && batch.pending_jobs == 0 {
                batch.status = if batch.failed_jobs > 0 {
                    BatchStatus::Failed
                } else {
                    BatchStatus::Completed
                };
            }
            Ok(batch.clone())
        })
    }

    fn record_job_failure(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        let id = id.clone();
        let job_id = job_id.to_string();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let batch = guard
                .get_mut(&id)
                .ok_or_else(|| JobError::Fatal(format!("batch {} not found", id.0)))?;
            let mut outcomes = self
                .outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if outcomes.contains_key(&(id.clone(), job_id.clone())) {
                return Ok(batch.clone());
            }
            outcomes.insert((id, job_id), "failure");
            batch.failed_jobs = batch.failed_jobs.saturating_add(1);
            batch.pending_jobs = batch.pending_jobs.saturating_sub(1);
            if batch.status != BatchStatus::Cancelled && batch.pending_jobs == 0 {
                batch.status = BatchStatus::Failed;
            }
            Ok(batch.clone())
        })
    }

    fn try_claim_then(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Why: match the SQL store, where an UPDATE on a missing row affects zero rows
            // and is reported as "not claimed" rather than a fatal error.
            let Some(batch) = guard.get_mut(&id) else {
                return Ok(false);
            };
            if batch.then_dispatched {
                Ok(false)
            } else {
                batch.then_dispatched = true;
                Ok(true)
            }
        })
    }

    fn release_then_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(batch) = guard.get_mut(&id) {
                batch.then_dispatched = false;
            }
            Ok(())
        })
    }

    fn try_claim_finally(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let batch = guard
                .get_mut(&id)
                .ok_or_else(|| JobError::Fatal(format!("batch {} not found", id.0)))?;
            if batch.finally_dispatched {
                Ok(false)
            } else {
                batch.finally_dispatched = true;
                Ok(true)
            }
        })
    }

    fn release_finally_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(batch) = guard.get_mut(&id) {
                batch.finally_dispatched = false;
            }
            Ok(())
        })
    }

    fn cancel(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut guard = self
                .batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(batch) = guard.get_mut(&id)
                && batch.status == BatchStatus::Running
            {
                batch.status = BatchStatus::Cancelled;
            }
            Ok(())
        })
    }
}
