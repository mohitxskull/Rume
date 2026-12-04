//! Queued broadcast delivery: a serializable [`BroadcastJob`] and its worker handler.

use std::sync::Arc;

use rume_messaging::jobs::{BoxFuture, Job, JobContext, JobError, JobHandler};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::broadcast::channel::Channel;
use crate::broadcast::dispatcher::{BroadcastDelivery, BroadcastDispatcher};
use crate::broadcast::error::BroadcastError;
use crate::realtime::hub::{RealtimeEvent, RealtimeHub};

/// Default named queue for broadcast jobs.
pub const DEFAULT_BROADCAST_QUEUE: &str = "broadcasts";

/// A queued broadcast carrying everything needed to deliver it later.
///
/// The tenant is part of the payload and re-validated by
/// [`BroadcastJobHandler`] on delivery; it is also exposed through
/// [`Job::tenant_id`] so a multi-tenant queue can scope claims and
/// idempotency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BroadcastJob {
    /// Tenant the channels are interpreted inside.
    pub tenant_id: String,
    /// Wire event name.
    pub event: String,
    /// Channels to deliver to.
    pub channels: Vec<Channel>,
    /// Explicit JSON payload (already projected by [`Broadcast::payload`](crate::broadcast::Broadcast)).
    pub payload: Value,
    /// Optional socket ID excluded from delivery (`to_others`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except_socket: Option<String>,
    /// Named queue this job is routed to.
    #[serde(default = "default_queue")]
    pub queue: String,
}

fn default_queue() -> String {
    DEFAULT_BROADCAST_QUEUE.to_string()
}

impl BroadcastJob {
    /// Creates a broadcast job on the default broadcast queue.
    pub fn new(
        tenant_id: impl Into<String>,
        event: impl Into<String>,
        channels: Vec<Channel>,
        payload: Value,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            event: event.into(),
            channels,
            payload,
            except_socket: None,
            queue: default_queue(),
        }
    }

    /// Excludes `socket_id` from delivery.
    pub fn with_except_socket(mut self, socket_id: impl Into<String>) -> Self {
        self.except_socket = Some(socket_id.into());
        self
    }

    /// Routes the job to a named queue.
    pub fn with_queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = queue.into();
        self
    }
}

impl Job for BroadcastJob {
    const NAME: &'static str = "broadcast";

    fn tenant_id(&self) -> Option<String> {
        Some(self.tenant_id.clone())
    }

    fn queue(&self) -> &str {
        &self.queue
    }
}

/// Executes [`BroadcastJob`]s by delivering them through a [`BroadcastDelivery`].
#[derive(Clone)]
pub struct BroadcastJobHandler {
    delivery: Arc<dyn BroadcastDelivery>,
}

impl BroadcastJobHandler {
    /// Creates a handler over an arbitrary delivery seam.
    pub fn new(delivery: Arc<dyn BroadcastDelivery>) -> Self {
        Self { delivery }
    }

    /// Creates a handler that delivers through `dispatcher`.
    pub fn from_dispatcher(dispatcher: BroadcastDispatcher) -> Self {
        Self::new(Arc::new(dispatcher))
    }

    /// Returns the underlying delivery seam.
    pub fn delivery(&self) -> &Arc<dyn BroadcastDelivery> {
        &self.delivery
    }
}

impl JobHandler<BroadcastJob> for BroadcastJobHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        job: BroadcastJob,
    ) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            // Why: the job payload crosses a process boundary, so the tenant is
            // re-validated on delivery rather than trusted from the producer.
            RealtimeHub::validate_segment("tenant_id", &job.tenant_id).map_err(|err| {
                tracing::warn!(error = %err, "broadcast job has an invalid tenant id");
                JobError::Fatal("invalid broadcast tenant".to_string())
            })?;
            for channel in &job.channels {
                channel
                    .validate()
                    .map_err(|err| JobError::Fatal(err.to_string()))?;
            }
            if job.channels.is_empty() {
                return Ok(());
            }

            let mut event = RealtimeEvent::new(job.event, job.payload);
            if let Some(socket_id) = job.except_socket {
                event = event.except_socket(socket_id);
            }

            for channel in &job.channels {
                self.delivery
                    .deliver(&job.tenant_id, channel, event.clone())
                    .await
                    .map_err(job_error_for)?;
            }
            Ok(())
        })
    }
}

fn job_error_for(err: BroadcastError) -> JobError {
    match err {
        // Why: transport/shutdown failures may succeed on retry; validation and
        // payload failures never will, so they fail fast instead of burning attempts.
        BroadcastError::Unavailable | BroadcastError::Delivery => {
            JobError::Retryable(err.to_string())
        }
        _ => JobError::Fatal(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use rume_messaging::jobs::BoxFuture;
    use serde_json::json;

    use super::*;
    use crate::broadcast::dispatcher::BroadcastFake;

    #[derive(Debug)]
    struct FailingDelivery;

    impl BroadcastDelivery for FailingDelivery {
        fn deliver<'a>(
            &'a self,
            _tenant_id: &'a str,
            _channel: &'a Channel,
            _event: RealtimeEvent,
        ) -> BoxFuture<'a, Result<(), BroadcastError>> {
            Box::pin(async { Err(BroadcastError::Delivery) })
        }
    }

    fn context() -> JobContext {
        JobContext::new("job-1", 1, 3)
    }

    #[test]
    fn broadcast_job_round_trips_with_tenant_queue_and_exclusion() {
        let job = BroadcastJob::new(
            "acme",
            "order.shipped",
            vec![Channel::private("orders.42"), Channel::public("lobby")],
            json!({ "order_id": 42 }),
        )
        .with_except_socket("tab-a")
        .with_queue("broadcasts");

        let encoded = serde_json::to_vec(&job).expect("serialize");
        let decoded: BroadcastJob = serde_json::from_slice(&encoded).expect("deserialize");
        assert_eq!(decoded, job);
        assert_eq!(decoded.tenant_id(), Some("acme".to_string()));
        assert_eq!(decoded.queue(), "broadcasts");
        assert_eq!(BroadcastJob::NAME, "broadcast");
    }

    #[test]
    fn broadcast_job_defaults_to_the_broadcast_queue() {
        let job = BroadcastJob::new("acme", "ping", vec![Channel::public("lobby")], json!({}));
        assert_eq!(job.queue(), DEFAULT_BROADCAST_QUEUE);
        let decoded: BroadcastJob = serde_json::from_value(json!({
            "tenant_id": "acme",
            "event": "ping",
            "channels": [{"Public": "lobby"}],
            "payload": {},
        }))
        .expect("deserialize without queue");
        assert_eq!(decoded.queue(), DEFAULT_BROADCAST_QUEUE);
    }

    #[tokio::test]
    async fn handler_delivers_every_channel_with_exclusion() {
        let fake = BroadcastFake::new();
        let handler = BroadcastJobHandler::new(Arc::new(fake.clone()));
        let job = BroadcastJob::new(
            "acme",
            "order.shipped",
            vec![Channel::private("orders.42"), Channel::public("lobby")],
            json!({ "order_id": 42 }),
        )
        .with_except_socket("tab-a");

        handler.handle(&context(), job).await.expect("handle");

        fake.assert_broadcasted("acme", &Channel::private("orders.42"), "order.shipped");
        fake.assert_broadcasted("acme", &Channel::public("lobby"), "order.shipped");
        fake.assert_not_broadcasted("other", &Channel::private("orders.42"), "order.shipped");
        fake.assert_broadcasted_where(|record| {
            record.event.socket_id.as_deref() == Some("tab-a")
                && record.event.data == json!({ "order_id": 42 })
        });
    }

    #[tokio::test]
    async fn handler_rejects_invalid_tenant_and_channels_as_fatal() {
        let fake = BroadcastFake::new();
        let handler = BroadcastJobHandler::new(Arc::new(fake.clone()));

        let bad_tenant = BroadcastJob::new(
            "bad:tenant",
            "ping",
            vec![Channel::public("lobby")],
            json!({}),
        );
        assert!(matches!(
            handler.handle(&context(), bad_tenant).await,
            Err(JobError::Fatal(_))
        ));

        let bad_channel = BroadcastJob::new(
            "acme",
            "ping",
            vec![Channel::private("bad:channel")],
            json!({}),
        );
        assert!(matches!(
            handler.handle(&context(), bad_channel).await,
            Err(JobError::Fatal(_))
        ));
        fake.assert_nothing_broadcasted();
    }

    #[tokio::test]
    async fn handler_maps_delivery_failures_to_retryable() {
        let handler = BroadcastJobHandler::new(Arc::new(FailingDelivery));
        let job = BroadcastJob::new("acme", "ping", vec![Channel::public("lobby")], json!({}));
        assert!(matches!(
            handler.handle(&context(), job).await,
            Err(JobError::Retryable(_))
        ));
    }
}
