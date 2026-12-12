use std::time::Duration;

use rume_foundation::time::Clock;

use crate::jobs::error::JobError;
use crate::jobs::job::{QueuedJob, RawJob};
use crate::jobs::queue::JobQueue;
use crate::jobs::retry::RetryPolicy;
use crate::jobs::worker::JobRegistry;

use super::store::BatchStore;
use super::types::{BatchStatus, JobBatch};

impl JobBatch {
    fn then_callback_spec(&self) -> Option<(String, Vec<u8>, String)> {
        if self.status == BatchStatus::Completed
            && let (Some(name), Some(payload)) = (&self.then_job_name, &self.then_job_payload)
        {
            Some((
                name.clone(),
                payload.clone(),
                format!("batch:{}:then", self.id.0),
            ))
        } else {
            None
        }
    }

    fn finally_callback_spec(&self) -> Option<(String, Vec<u8>, String)> {
        if matches!(
            self.status,
            BatchStatus::Completed | BatchStatus::Failed | BatchStatus::Cancelled
        ) && let (Some(name), Some(payload)) =
            (&self.finally_job_name, &self.finally_job_payload)
        {
            Some((
                name.clone(),
                payload.clone(),
                format!("batch:{}:finally", self.id.0),
            ))
        } else {
            None
        }
    }

    /// Dispatches terminal callbacks (`then` if all succeeded, `finally` on any terminal state)
    /// directly via `registry`, claiming `then` and `finally` independently in `store` so a
    /// `finally` failure after `then` succeeded never re-executes `then` on retry (`RC-14`).
    pub async fn dispatch_callbacks<S: BatchStore>(
        &self,
        store: &S,
        registry: &JobRegistry,
        clock: &dyn Clock,
    ) -> Result<(), JobError> {
        if let Some((name, payload, idemp_key)) = self.then_callback_spec()
            && store.try_claim_then(&self.id).await?
        {
            let queued = QueuedJob {
                id: rume_foundation::id::uuid_v4().to_string(),
                name,
                queue: "default".to_string(),
                priority: 0,
                payload,
                attempt: 1,
                retry_policy: RetryPolicy::default(),
                timeout: Some(Duration::from_secs(60)),
                idempotency_key: Some(idemp_key),
                tenant_id: None,
                assigned_worker: None,
                lease_token: None,
                available_at: clock.monotonic_now(),
                lease_duration: Duration::from_secs(60),
                trace_context: None,
            };
            if let Err(err) = registry.dispatch(&queued).await {
                if let Err(release_err) = store.release_then_claim(&self.id).await {
                    tracing::error!(
                        batch_id = %self.id.0,
                        dispatch_error = %err,
                        release_error = %release_err,
                        "Failed to release batch `then` callback claim after dispatch failure"
                    );
                    return Err(JobError::Fatal(format!(
                        "batch `then` callback dispatch failed ({err}); release claim failed ({release_err})"
                    )));
                }
                return Err(err);
            }
        }

        if let Some((name, payload, idemp_key)) = self.finally_callback_spec()
            && store.try_claim_finally(&self.id).await?
        {
            let queued = QueuedJob {
                id: rume_foundation::id::uuid_v4().to_string(),
                name,
                queue: "default".to_string(),
                priority: 0,
                payload,
                attempt: 1,
                retry_policy: RetryPolicy::default(),
                timeout: Some(Duration::from_secs(60)),
                idempotency_key: Some(idemp_key),
                tenant_id: None,
                assigned_worker: None,
                lease_token: None,
                available_at: clock.monotonic_now(),
                lease_duration: Duration::from_secs(60),
                trace_context: None,
            };
            if let Err(err) = registry.dispatch(&queued).await {
                if let Err(release_err) = store.release_finally_claim(&self.id).await {
                    tracing::error!(
                        batch_id = %self.id.0,
                        dispatch_error = %err,
                        release_error = %release_err,
                        "Failed to release batch `finally` callback claim after dispatch failure"
                    );
                    return Err(JobError::Fatal(format!(
                        "batch `finally` callback dispatch failed ({err}); release claim failed ({release_err})"
                    )));
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Enqueues terminal callbacks (`then` if all succeeded, `finally` on any terminal state)
    /// onto `queue`, claiming `then` and `finally` independently in `store` (`RC-14`).
    pub async fn dispatch_callbacks_to_queue<S: BatchStore, Q: JobQueue>(
        &self,
        store: &S,
        queue: &Q,
    ) -> Result<(), JobError> {
        if let Some((name, payload, idemp_key)) = self.then_callback_spec()
            && store.try_claim_then(&self.id).await?
        {
            let raw = RawJob {
                name,
                queue: "default".to_string(),
                priority: 0,
                payload,
                retry_policy: RetryPolicy::default(),
                timeout: Some(Duration::from_secs(60)),
                idempotency_key: Some(idemp_key),
                tenant_id: None,
                trace_context: None,
            };
            if let Err(err) = queue.enqueue_raw(raw, Duration::ZERO).await {
                if let Err(release_err) = store.release_then_claim(&self.id).await {
                    tracing::error!(
                        batch_id = %self.id.0,
                        dispatch_error = %err,
                        release_error = %release_err,
                        "Failed to release batch `then` callback claim after enqueue failure"
                    );
                    return Err(JobError::Fatal(format!(
                        "batch `then` callback enqueue failed ({err}); release claim failed ({release_err})"
                    )));
                }
                return Err(err);
            }
        }

        if let Some((name, payload, idemp_key)) = self.finally_callback_spec()
            && store.try_claim_finally(&self.id).await?
        {
            let raw = RawJob {
                name,
                queue: "default".to_string(),
                priority: 0,
                payload,
                retry_policy: RetryPolicy::default(),
                timeout: Some(Duration::from_secs(60)),
                idempotency_key: Some(idemp_key),
                tenant_id: None,
                trace_context: None,
            };
            if let Err(err) = queue.enqueue_raw(raw, Duration::ZERO).await {
                if let Err(release_err) = store.release_finally_claim(&self.id).await {
                    tracing::error!(
                        batch_id = %self.id.0,
                        dispatch_error = %err,
                        release_error = %release_err,
                        "Failed to release batch `finally` callback claim after enqueue failure"
                    );
                    return Err(JobError::Fatal(format!(
                        "batch `finally` callback enqueue failed ({err}); release claim failed ({release_err})"
                    )));
                }
                return Err(err);
            }
        }
        Ok(())
    }
}
