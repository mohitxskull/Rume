//! Typed background job declarations and execution contracts.

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use rume_foundation::time::{Clock, MonotonicInstant};

use crate::jobs::error::JobError;
use crate::jobs::retry::RetryPolicy;

/// Pinned boxed future type alias for async job handler operations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Trait defining a typed background job payload and retry semantics.
pub trait Job: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// Unique canonical name identifying this job type in queues and logs (e.g. "send_welcome_email").
    const NAME: &'static str;

    /// Execution retry policy for this job.
    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy::default()
    }

    /// Execution timeout for a single attempt.
    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(60))
    }

    /// Optional idempotency key ensuring deduplication and at-most-once execution.
    fn idempotency_key(&self) -> Option<String> {
        None
    }

    /// Optional tenant identifier for multi-tenant queue and idempotency scoping.
    fn tenant_id(&self) -> Option<String> {
        None
    }

    /// Optional W3C TraceContext traceparent string propagating distributed trace identity.
    fn trace_context(&self) -> Option<String> {
        None
    }

    /// Named queue to route this job into (defaults to `"default"`).
    fn queue(&self) -> &str {
        "default"
    }

    /// Numeric priority for this job (higher values dequeue first, defaults to `0`).
    fn priority(&self) -> i32 {
        0
    }
}

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Execution context provided to a job handler.
#[derive(Debug, Clone)]
pub struct JobContext {
    /// Unique identifier for this queued job instance.
    pub id: String,
    /// Current attempt number (starting at 1).
    pub attempt: u32,
    /// Maximum allowed attempts before DLQ.
    pub max_attempts: u32,
    /// Optional cancellation signal triggered during graceful worker shutdown.
    pub cancellation: Option<Arc<AtomicBool>>,
    /// Optional W3C TraceContext traceparent string.
    pub trace_context: Option<String>,
}

impl JobContext {
    /// Creates a new job execution context.
    pub fn new(id: impl Into<String>, attempt: u32, max_attempts: u32) -> Self {
        Self {
            id: id.into(),
            attempt,
            max_attempts,
            cancellation: None,
            trace_context: rume_observability::TraceContext::current().map(|tc| tc.to_string()),
        }
    }

    /// Attaches a cancellation token to the job context.
    pub fn with_cancellation(mut self, cancellation: Arc<AtomicBool>) -> Self {
        self.cancellation = Some(cancellation);
        self
    }

    /// Attaches a W3C trace context string to the job context.
    pub fn with_trace_context(mut self, trace_context: impl Into<String>) -> Self {
        self.trace_context = Some(trace_context.into());
        self
    }

    /// Checks if the worker has requested graceful cancellation.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(false)
    }
}

/// Handler responsible for executing a specific background job type.
pub trait JobHandler<J: Job>: Send + Sync + 'static {
    /// Executes the job payload within the given context.
    fn handle<'a>(&'a self, ctx: &'a JobContext, job: J) -> BoxFuture<'a, Result<(), JobError>>;
}

/// Internal envelope for a serialized job queued in storage.
#[derive(Debug, Clone)]
pub struct QueuedJob {
    /// Unique job identifier.
    pub id: String,
    /// Job type identifier.
    pub name: String,
    /// Named queue this job belongs to (defaults to `"default"`).
    pub queue: String,
    /// Numeric priority (higher values dequeue first, defaults to `0`).
    pub priority: i32,
    /// Serialized JSON payload.
    pub payload: Vec<u8>,
    /// Current attempt count.
    pub attempt: u32,
    /// Job retry strategy.
    pub retry_policy: RetryPolicy,
    /// Execution timeout for a single attempt.
    pub timeout: Option<Duration>,
    /// Optional idempotency key for deduplication.
    pub idempotency_key: Option<String>,
    /// Optional tenant identifier for multi-tenant isolation.
    pub tenant_id: Option<String>,
    /// Identifier of the worker node actively executing this job.
    pub assigned_worker: Option<String>,
    /// Unique lease token fencing this claim attempt.
    pub lease_token: Option<rume_data::coordination::LeaseToken>,
    /// Earliest time when this job is eligible for execution.
    pub available_at: MonotonicInstant,
    /// Lease duration granted for this execution attempt.
    pub lease_duration: Duration,
    /// Optional W3C TraceContext traceparent string.
    pub trace_context: Option<String>,
}

impl QueuedJob {
    /// Time remaining before this job is eligible to run, saturating at zero.
    ///
    /// Use this at Tokio timer boundaries:
    /// `tokio::time::sleep(job.available_delay(&clock)).await`. Never convert
    /// [`MonotonicInstant`] into a Tokio instant or compare the two clock
    /// domains directly.
    pub fn available_delay(&self, clock: &dyn Clock) -> Duration {
        self.available_at
            .saturating_duration_since(clock.monotonic_now())
    }
}

/// Pre-serialized job specification used by [`crate::jobs::batch::BatchBuilder`] and
/// [`crate::jobs::queue::JobQueue::enqueue_raw`].
#[derive(Debug, Clone)]
pub struct RawJob {
    /// Job type identifier (`Job::NAME`).
    pub name: String,
    /// Named queue this job belongs to.
    pub queue: String,
    /// Numeric priority (higher values dequeue first).
    pub priority: i32,
    /// Serialized JSON payload.
    pub payload: Vec<u8>,
    /// Execution retry strategy.
    pub retry_policy: RetryPolicy,
    /// Execution timeout for a single attempt.
    pub timeout: Option<Duration>,
    /// Optional idempotency key for deduplication.
    pub idempotency_key: Option<String>,
    /// Optional tenant identifier.
    pub tenant_id: Option<String>,
    /// Optional W3C TraceContext traceparent string.
    pub trace_context: Option<String>,
}

impl RawJob {
    /// Serializes a typed [`Job`] into a [`RawJob`] envelope.
    pub fn from_job<J: Job>(job: J, trace_context: Option<String>) -> Result<Self, JobError> {
        let payload =
            serde_json::to_vec(&job).map_err(|e| JobError::Serialization(e.to_string()))?;
        Ok(Self {
            name: J::NAME.to_string(),
            queue: job.queue().to_string(),
            priority: job.priority(),
            payload,
            retry_policy: job.retry_policy(),
            timeout: job.timeout(),
            idempotency_key: job.idempotency_key(),
            tenant_id: job.tenant_id(),
            trace_context: trace_context.or_else(|| job.trace_context()),
        })
    }
}
