use std::time::Duration;

use crate::jobs::error::JobError;
use crate::jobs::job::{Job, RawJob};
use crate::jobs::queue::JobQueue;

use super::store::BatchStore;
use super::types::{BatchId, BatchStatus, JobBatch};

/// Fluent builder for constructing and dispatching a [`JobBatch`].
#[derive(Debug, Default)]
pub struct BatchBuilder {
    name: String,
    jobs: Vec<RawJob>,
    then_job: Option<(String, Vec<u8>)>,
    finally_job: Option<(String, Vec<u8>)>,
    build_error: Option<String>,
}

impl BatchBuilder {
    /// Starts building a new job batch with the given name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Returns the configured batch name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Adds a typed job to the batch.
    pub fn add_job<J: Job>(mut self, job: J) -> Self {
        match RawJob::from_job(job, None) {
            Ok(raw) => self.jobs.push(raw),
            Err(e) => {
                if self.build_error.is_none() {
                    self.build_error = Some(e.to_string());
                }
            }
        }
        self
    }

    /// Registers a `then` callback job executed only if all batch jobs succeed.
    pub fn then<J: Job>(mut self, job: J) -> Self {
        match serde_json::to_vec(&job) {
            Ok(payload) => self.then_job = Some((J::NAME.to_string(), payload)),
            Err(e) => {
                if self.build_error.is_none() {
                    self.build_error = Some(e.to_string());
                }
            }
        }
        self
    }

    /// Registers a `finally` callback job executed when the batch reaches any terminal state.
    pub fn finally<J: Job>(mut self, job: J) -> Self {
        match serde_json::to_vec(&job) {
            Ok(payload) => self.finally_job = Some((J::NAME.to_string(), payload)),
            Err(e) => {
                if self.build_error.is_none() {
                    self.build_error = Some(e.to_string());
                }
            }
        }
        self
    }

    fn build_record(self) -> Result<(JobBatch, Vec<RawJob>), JobError> {
        if let Some(err) = self.build_error {
            return Err(JobError::Serialization(err));
        }
        if self.jobs.is_empty() {
            return Err(JobError::Fatal(
                "cannot create a batch with 0 jobs".to_string(),
            ));
        }
        let total = u32::try_from(self.jobs.len()).unwrap_or(u32::MAX);
        let (then_job_name, then_job_payload) = match self.then_job {
            Some((n, p)) => (Some(n), Some(p)),
            None => (None, None),
        };
        let (finally_job_name, finally_job_payload) = match self.finally_job {
            Some((n, p)) => (Some(n), Some(p)),
            None => (None, None),
        };
        let batch = JobBatch {
            id: BatchId(rume_foundation::id::uuid_v4().to_string()),
            name: self.name,
            total_jobs: total,
            pending_jobs: total,
            completed_jobs: 0,
            failed_jobs: 0,
            status: BatchStatus::Running,
            then_job_name,
            then_job_payload,
            finally_job_name,
            finally_job_payload,
            then_dispatched: false,
            finally_dispatched: false,
        };
        Ok((batch, self.jobs))
    }

    /// Persists the batch record in `store` without enqueueing jobs onto a queue.
    pub async fn create_in_store<S: BatchStore>(self, store: &S) -> Result<JobBatch, JobError> {
        let (batch, _) = self.build_record()?;
        store.create_batch(batch).await
    }

    /// Persists the batch and enqueues all constituent jobs.
    pub async fn dispatch<Q: JobQueue, S: BatchStore>(
        self,
        queue: &Q,
        store: &S,
    ) -> Result<JobBatch, JobError> {
        let (batch, jobs) = self.build_record()?;
        let total = jobs.len();
        let created = store.create_batch(batch).await?;
        for (idx, job) in jobs.into_iter().enumerate() {
            if let Err(err) = queue.enqueue_raw(job, Duration::ZERO).await {
                // Why: account for every job that was never enqueued so `pending_jobs`,
                // `failed_jobs`, and `status` stay accurate instead of hanging forever
                // waiting on jobs that never entered the queue.
                for failed_idx in idx..total {
                    let _ = store
                        .record_job_failure(&created.id, &format!("enqueue-failed-{failed_idx}"))
                        .await;
                }
                return Err(err);
            }
        }
        Ok(created)
    }

    /// Persists the batch and enqueues all constituent jobs inside `tx`.
    ///
    /// The batch record and its child jobs commit or roll back together with
    /// the caller's transaction.
    pub async fn dispatch_tx<
        Q: JobQueue,
        S: BatchStore,
        T: rume_data::persistence::DatabaseTransaction,
    >(
        self,
        tx: &mut T,
        queue: &Q,
        store: &S,
    ) -> Result<JobBatch, JobError> {
        let (batch, jobs) = self.build_record()?;
        let total = jobs.len();
        let created = store.create_batch_tx(tx, batch).await?;
        for (idx, job) in jobs.into_iter().enumerate() {
            if let Err(err) = queue.enqueue_raw_tx(tx, job, Duration::ZERO).await {
                for failed_idx in idx..total {
                    let _ = store
                        .record_job_failure(&created.id, &format!("enqueue-failed-{failed_idx}"))
                        .await;
                }
                return Err(err);
            }
        }
        Ok(created)
    }
}
