//! Outbound webhook delivery with HMAC signing for Rume.

pub mod dispatcher;
pub mod retry;
pub mod signer;
pub mod store;

pub use dispatcher::{
    ReqwestWebhookTransport, ReqwestWebhookTransportBuilder, WebhookDeliveryJob,
    WebhookDeliveryJobHandler, WebhookDispatcher, WebhookHttpResponse, WebhookTransport,
};
pub use retry::{WebhookRetryConfig, WebhookRetryService};
pub use signer::sign_webhook_payload;
pub use store::{
    InMemoryWebhookDeliveryStore, SqlWebhookDeliveryStore, WEBHOOK_DELIVERIES_MIGRATION_ID,
    WebhookDeliveryRecord, WebhookDeliveryStatus, WebhookDeliveryStore, migrations,
};

use secrecy::SecretString;
use thiserror::Error;

/// Errors returned by outbound webhook signing, storage, or delivery.
#[derive(Debug, Error)]
pub enum WebhookError {
    /// Failed to serialize or deserialize a webhook payload.
    #[error("webhook serialization error: {0}")]
    Serialization(String),
    /// Failed to persist or query a webhook delivery record.
    #[error("webhook store error: {0}")]
    Store(String),
    /// HTTP transport failure while delivering a webhook.
    #[error("webhook transport error: {0}")]
    Transport(String),
    /// Requested webhook endpoint was not registered.
    #[error("webhook endpoint not found: {0}")]
    EndpointNotFound(String),
}

/// Configuration for an outbound webhook subscription endpoint.
#[derive(Debug, Clone)]
pub struct WebhookEndpoint {
    /// Unique identifier for this webhook endpoint.
    pub id: String,
    /// Optional tenant scope for multi-tenant webhook isolation.
    pub tenant_id: Option<String>,
    /// Destination HTTPS/HTTP URL to receive webhook POST requests.
    pub url: String,
    /// Shared HMAC-SHA256 signing secret.
    pub secret: SecretString,
    /// Event types subscribed to (empty or `"*"` matches all events).
    pub events: Vec<String>,
    /// Whether this endpoint is currently active.
    pub active: bool,
}

impl WebhookEndpoint {
    /// Creates a new active [`WebhookEndpoint`] subscribed to all events.
    pub fn new(id: impl Into<String>, url: impl Into<String>, secret: SecretString) -> Self {
        Self {
            id: id.into(),
            tenant_id: None,
            url: url.into(),
            secret,
            events: Vec::new(),
            active: true,
        }
    }

    /// Scopes the endpoint to a specific tenant.
    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Restricts delivery to the specified event types.
    pub fn with_events<I, S>(mut self, events: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.events = events.into_iter().map(Into::into).collect();
        self
    }

    /// Sets whether this endpoint is active.
    pub fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    /// Returns `true` if this endpoint is active and subscribed to `event_type`.
    pub fn subscribes_to(&self, event_type: &str) -> bool {
        self.active
            && (self.events.is_empty() || self.events.iter().any(|e| e == "*" || e == event_type))
    }
}

/// One request captured by [`TestWebhookTransport`].
#[derive(Debug, Clone)]
pub struct RecordedWebhookRequest {
    /// Destination URL.
    pub url: String,
    /// `X-Rume-Signature` header value.
    pub signature: String,
    /// Event type.
    pub event_type: String,
    /// Delivery identifier.
    pub delivery_id: String,
    /// Raw request body.
    pub body: Vec<u8>,
}

/// In-memory [`WebhookTransport`] test double recording requests.
#[derive(Debug, Default)]
pub struct TestWebhookTransport {
    responses: std::sync::Mutex<Vec<Result<WebhookHttpResponse, WebhookError>>>,
    requests: std::sync::Mutex<Vec<RecordedWebhookRequest>>,
}

impl TestWebhookTransport {
    /// Creates a transport returning `responses` in order.
    pub fn new(responses: Vec<Result<WebhookHttpResponse, WebhookError>>) -> Self {
        Self {
            responses: std::sync::Mutex::new(responses),
            requests: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Creates a transport returning a single `status` response.
    pub fn with_status(status: u16) -> Self {
        Self::new(vec![Ok(WebhookHttpResponse { status, body: None })])
    }

    /// Returns every recorded request.
    pub fn requests(&self) -> Vec<RecordedWebhookRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// Asserts the `index`-th request carries a valid HMAC for `secret`.
    pub fn assert_signed_with(
        &self,
        index: usize,
        secret: &SecretString,
    ) -> RecordedWebhookRequest {
        let request = self
            .requests()
            .get(index)
            .cloned()
            .unwrap_or_else(|| panic!("no webhook request recorded at index {index}"));
        let timestamp = request
            .signature
            .split(',')
            .find_map(|part| part.strip_prefix("t="))
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("malformed signature header: {}", request.signature));
        let expected = sign_webhook_payload(secret, timestamp, &request.body);
        assert_eq!(
            request.signature, expected,
            "webhook signature mismatch for request {index}"
        );
        request
    }
}

impl WebhookTransport for TestWebhookTransport {
    fn send<'a>(
        &'a self,
        url: &'a str,
        signature_header: &'a str,
        event_type: &'a str,
        delivery_id: &'a str,
        body: Vec<u8>,
    ) -> crate::outbox::repository::BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>> {
        let request = RecordedWebhookRequest {
            url: url.to_owned(),
            signature: signature_header.to_owned(),
            event_type: event_type.to_owned(),
            delivery_id: delivery_id.to_owned(),
            body,
        };
        self.requests.lock().unwrap().push(request);
        let next = self.responses.lock().unwrap().remove(0);
        Box::pin(async move { next })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use secrecy::SecretString;

    use super::*;
    use crate::jobs::RetryPolicy;

    #[tokio::test]
    async fn outbound_webhook_dispatcher_signs_and_logs_delivery_with_backoff() {
        let store = Arc::new(InMemoryWebhookDeliveryStore::new());
        let transport = Arc::new(TestWebhookTransport::new(vec![
            Ok(WebhookHttpResponse {
                status: 503,
                body: Some("unavailable".into()),
            }),
            Ok(WebhookHttpResponse {
                status: 200,
                body: Some("ok".into()),
            }),
        ]));

        let dispatcher = WebhookDispatcher::new(store.clone(), transport.clone())
            .with_retry_policy(
                RetryPolicy::new()
                    .with_max_attempts(3)
                    .with_initial_backoff(Duration::from_millis(1))
                    .with_max_backoff(Duration::from_millis(50)),
            );

        let secret = SecretString::from("whsec_test_secret".to_string());
        let endpoint = WebhookEndpoint::new("ep-1", "https://example.test/webhook", secret.clone())
            .with_events(["order.paid"]);
        dispatcher.register_endpoint(endpoint);

        let records = dispatcher
            .dispatch_event(
                None,
                "order.paid",
                serde_json::json!({"order_id": "ord-123"}),
            )
            .await
            .expect("dispatch_event");
        assert_eq!(records.len(), 1);
        let delivery_id = records[0].id.clone();

        let after_first = store
            .get(&delivery_id)
            .await
            .expect("get")
            .expect("delivery exists");
        assert_eq!(after_first.status, WebhookDeliveryStatus::Pending);
        assert_eq!(after_first.attempt, 1);
        assert!(after_first.next_attempt_at.is_some());
        assert_eq!(after_first.last_response.as_deref(), Some("HTTP 503"));

        // Make the retry due now instead of sleeping through the backoff.
        let mut due = store
            .get(&delivery_id)
            .await
            .expect("get")
            .expect("delivery exists");
        due.next_attempt_at = Some(rume_foundation::time::now() - chrono::Duration::seconds(1));
        store.upsert(due).await.expect("expedite retry");
        let retried = dispatcher
            .process_due_deliveries(10)
            .await
            .expect("process_due");
        assert_eq!(retried, 1);

        let after_second = store
            .get(&delivery_id)
            .await
            .expect("get")
            .expect("delivery exists");
        assert_eq!(after_second.status, WebhookDeliveryStatus::Delivered);
        assert_eq!(after_second.attempt, 2);
        assert!(after_second.next_attempt_at.is_none());
        assert_eq!(after_second.last_response.as_deref(), Some("HTTP 200"));

        assert_eq!(transport.requests().len(), 2);
        let first = transport.assert_signed_with(0, &secret);
        assert_eq!(first.url, "https://example.test/webhook");
        assert_eq!(first.event_type, "order.paid");
        assert_eq!(first.delivery_id, delivery_id);
        assert!(!first.body.is_empty());
        transport.assert_signed_with(1, &secret);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sql_webhook_delivery_store_persists_and_queries_due_deliveries() {
        let backend = Arc::new(
            rume_data::persistence::SqliteBackend::in_memory()
                .await
                .expect("sqlite in-memory"),
        );
        let store = SqlWebhookDeliveryStore::from_migrated(backend)
            .await
            .expect("ensure_schema");

        let now = rume_foundation::time::now();
        let record = WebhookDeliveryRecord {
            id: "del-1".into(),
            endpoint_id: "ep-sql".into(),
            event_type: "user.created".into(),
            payload: r#"{"id":"u-1"}"#.into(),
            status: WebhookDeliveryStatus::Pending,
            attempt: 1,
            next_attempt_at: Some(now - chrono::Duration::seconds(5)),
            last_response: Some("HTTP 502".into()),
            lease_token: None,
            created_at: now,
            updated_at: now,
        };
        store.upsert(record.clone()).await.expect("upsert");

        let fetched = store.get("del-1").await.expect("get").expect("present");
        assert_eq!(fetched.endpoint_id, "ep-sql");
        assert_eq!(fetched.status, WebhookDeliveryStatus::Pending);

        let due = store.list_due(now, 10).await.expect("list_due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "del-1");

        let claimed = store
            .claim_due(now, 10, Duration::from_secs(30))
            .await
            .expect("claim_due");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].status, WebhookDeliveryStatus::InFlight);

        // Second concurrent claim before lease expiry must return empty.
        let claimed_again = store
            .claim_due(now, 10, Duration::from_secs(30))
            .await
            .expect("second claim_due");
        assert!(claimed_again.is_empty());
    }
}
