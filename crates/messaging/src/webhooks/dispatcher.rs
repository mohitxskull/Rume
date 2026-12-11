//! Outbound webhook dispatcher, HTTP transport, and Outbox/JobQueue integrations.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use rume_data::coordination::heartbeat::{LeaseHeartbeatGuard, LeaseRenewer, run_cancellable};
use rume_foundation::ssrf::{SsrfSafeDnsResolver, validate_host};
use serde::{Deserialize, Serialize};

use super::signer::sign_webhook_payload;
use super::store::{WebhookDeliveryRecord, WebhookDeliveryStatus, WebhookDeliveryStore};
use super::{WebhookEndpoint, WebhookError};
use crate::jobs::{Job, JobContext, JobError, JobHandler, RetryPolicy};
use crate::outbox::error::OutboxError;
use crate::outbox::message::OutboxMessage;
use crate::outbox::repository::BoxFuture;

const DEFAULT_WEBHOOK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WEBHOOK_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_WEBHOOK_CLAIM_LEASE: Duration = Duration::from_secs(60);
const MAX_WEBHOOK_RESPONSE_BYTES: usize = 4096;
/// Maximum number of concurrent endpoint deliveries during a single `dispatch_event` fan-out.
const MAX_CONCURRENT_WEBHOOK_FANOUT: usize = 8;

fn validate_webhook_url(
    url: &str,
    allow_private_networks: bool,
) -> Result<reqwest::Url, WebhookError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| WebhookError::Transport(format!("invalid webhook URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(WebhookError::Transport(format!(
            "unsupported webhook URL scheme '{}'",
            parsed.scheme()
        )));
    }
    let Some(host) = parsed.host_str() else {
        return Err(WebhookError::Transport("webhook URL missing host".into()));
    };
    if !allow_private_networks {
        validate_host(host).map_err(|reason| {
            WebhookError::Transport(format!("SSRF protection blocked webhook target: {reason}"))
        })?;
    }
    Ok(parsed)
}

/// `reqwest` glue around the shared [`SsrfSafeDnsResolver`].
///
/// Why: the resolver logic lives once in `rume-foundation::ssrf`; this local
/// newtype exists only because `reqwest::dns::Resolve` is a foreign trait and
/// the orphan rule requires a type local to this crate.
#[derive(Debug)]
struct ReqwestSsrfResolver;

impl reqwest::dns::Resolve for ReqwestSsrfResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = SsrfSafeDnsResolver
                .resolve(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn build_webhook_client(
    connect_timeout: Duration,
    timeout: Duration,
    allow_private_networks: bool,
) -> Result<reqwest::Client, WebhookError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect_timeout)
        .timeout(timeout);
    if !allow_private_networks {
        builder = builder.dns_resolver(Arc::new(ReqwestSsrfResolver));
    }
    builder
        .build()
        .map_err(|e| WebhookError::Transport(format!("failed to build webhook client: {e}")))
}

/// Hardened builder for [`ReqwestWebhookTransport`].
///
/// Why: exposing an arbitrary `with_client(reqwest::Client)` would allow callers to bypass
/// the SSRF DNS resolver and `Policy::none()`. This builder lets callers tune timeouts and
/// private-network opt-in while always attaching the hardened redirect and DNS policies.
#[derive(Debug, Clone)]
pub struct ReqwestWebhookTransportBuilder {
    connect_timeout: Duration,
    timeout: Duration,
    allow_private_networks: bool,
}

impl Default for ReqwestWebhookTransportBuilder {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_WEBHOOK_CONNECT_TIMEOUT,
            timeout: DEFAULT_WEBHOOK_TIMEOUT,
            allow_private_networks: false,
        }
    }
}

impl ReqwestWebhookTransportBuilder {
    /// Sets the TCP connect timeout.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets the total per-request timeout.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Configures whether private, loopback, and link-local network targets are permitted.
    ///
    /// Defaults to `false`. Enable only for local integration tests.
    pub fn allow_private_networks(mut self, allow: bool) -> Self {
        self.allow_private_networks = allow;
        self
    }

    /// Builds a hardened [`ReqwestWebhookTransport`].
    pub fn build(self) -> Result<ReqwestWebhookTransport, WebhookError> {
        let client = build_webhook_client(
            self.connect_timeout,
            self.timeout,
            self.allow_private_networks,
        )?;
        Ok(ReqwestWebhookTransport {
            client,
            allow_private_networks: self.allow_private_networks,
        })
    }
}

/// HTTP response returned by a [`WebhookTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookHttpResponse {
    /// HTTP status code returned by the webhook receiver.
    pub status: u16,
    /// Optional response body snippet.
    pub body: Option<String>,
}

/// Transport abstraction for sending signed outbound webhook HTTP requests.
pub trait WebhookTransport: std::fmt::Debug + Send + Sync + 'static {
    /// Sends a signed POST request to `url` with `X-Rume-Signature` and metadata headers.
    fn send<'a>(
        &'a self,
        url: &'a str,
        signature_header: &'a str,
        event_type: &'a str,
        delivery_id: &'a str,
        body: Vec<u8>,
    ) -> BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>>;
}

/// Default [`WebhookTransport`] backed by `reqwest::Client`.
#[derive(Debug, Clone)]
pub struct ReqwestWebhookTransport {
    client: reqwest::Client,
    allow_private_networks: bool,
}

impl ReqwestWebhookTransport {
    /// Creates a new [`ReqwestWebhookTransport`] with SSRF protection, disabled redirects,
    /// and bounded connect/request timeouts.
    pub fn try_new() -> Result<Self, WebhookError> {
        Self::builder().build()
    }

    /// Returns a hardened [`ReqwestWebhookTransportBuilder`].
    pub fn builder() -> ReqwestWebhookTransportBuilder {
        ReqwestWebhookTransportBuilder::default()
    }
}

impl WebhookTransport for ReqwestWebhookTransport {
    fn send<'a>(
        &'a self,
        url: &'a str,
        signature_header: &'a str,
        event_type: &'a str,
        delivery_id: &'a str,
        body: Vec<u8>,
    ) -> BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>> {
        Box::pin(async move {
            let parsed_url = validate_webhook_url(url, self.allow_private_networks)?;
            let mut response = self
                .client
                .post(parsed_url)
                .header("Content-Type", "application/json")
                .header("X-Rume-Signature", signature_header)
                .header("X-Rume-Event", event_type)
                .header("X-Rume-Delivery", delivery_id)
                .body(body)
                .send()
                .await
                .map_err(|e| WebhookError::Transport(e.to_string()))?;

            let status = response.status();
            if status.is_redirection() {
                return Err(WebhookError::Transport(format!(
                    "webhook redirect rejected: HTTP {}",
                    status.as_u16()
                )));
            }

            let mut buf = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| WebhookError::Transport(e.to_string()))?
            {
                let remaining = MAX_WEBHOOK_RESPONSE_BYTES.saturating_sub(buf.len());
                if remaining == 0 {
                    break;
                }
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if buf.len() >= MAX_WEBHOOK_RESPONSE_BYTES {
                    break;
                }
            }
            let text = Some(String::from_utf8_lossy(&buf).into_owned());
            Ok(WebhookHttpResponse {
                status: status.as_u16(),
                body: text,
            })
        })
    }
}

/// Renews a webhook delivery lease while its HTTP attempt is in flight.
#[derive(Clone)]
struct WebhookLeaseRenewer {
    store: Arc<dyn WebhookDeliveryStore>,
    id: String,
    token: String,
    lease: Duration,
}

impl LeaseRenewer for WebhookLeaseRenewer {
    type Error = WebhookError;

    fn lease_ttl(&self) -> Duration {
        self.lease
    }

    fn renew(
        &self,
        _clock: &dyn rume_foundation::time::Clock,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> + Send {
        let store = Arc::clone(&self.store);
        let id = self.id.clone();
        let token = self.token.clone();
        let lease = self.lease;
        async move { store.renew_lease(&id, &token, lease).await }
    }
}

/// Dispatches signed outbound webhooks with exponential backoff and delivery logging.
#[derive(Debug, Clone)]
pub struct WebhookDispatcher {
    endpoints: Arc<RwLock<HashMap<String, WebhookEndpoint>>>,
    store: Arc<dyn WebhookDeliveryStore>,
    transport: Arc<dyn WebhookTransport>,
    retry_policy: RetryPolicy,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl WebhookDispatcher {
    /// Creates a new [`WebhookDispatcher`].
    pub fn new(store: Arc<dyn WebhookDeliveryStore>, transport: Arc<dyn WebhookTransport>) -> Self {
        Self {
            endpoints: Arc::new(RwLock::new(HashMap::new())),
            store,
            transport,
            retry_policy: RetryPolicy::default(),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for lease timestamps and retry scheduling.
    ///
    /// Injecting the clock keeps deliveries deterministic in tests; production
    /// keeps the system clock.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Configures the [`RetryPolicy`] used for failed or non-2xx deliveries.
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Registers an outbound webhook endpoint.
    pub fn register_endpoint(&self, endpoint: WebhookEndpoint) {
        if let Ok(mut guard) = self.endpoints.write() {
            guard.insert(endpoint.id.clone(), endpoint);
        }
    }

    fn matching_endpoints(
        &self,
        tenant_id: Option<&str>,
        event_type: &str,
    ) -> Vec<WebhookEndpoint> {
        let guard = match self.endpoints.read() {
            Ok(guard) => guard,
            Err(error) => {
                tracing::error!(error = %error, "webhook endpoint registry lock poisoned");
                return Vec::new();
            }
        };
        guard
            .values()
            .filter(|ep| ep.tenant_id.as_deref() == tenant_id && ep.subscribes_to(event_type))
            .cloned()
            .collect()
    }

    fn endpoint_by_id(&self, id: &str) -> Option<WebhookEndpoint> {
        let endpoints = match self.endpoints.read() {
            Ok(endpoints) => endpoints,
            Err(error) => {
                tracing::error!(error = %error, "webhook endpoint registry lock poisoned");
                return None;
            }
        };
        endpoints.get(id).cloned()
    }

    /// Dispatches `event_type` with `payload` to all active matching endpoints scoped to `tenant_id`
    /// with bounded concurrency (`MAX_CONCURRENT_WEBHOOK_FANOUT = 8`) so one slow or hung endpoint
    /// cannot stall delivery to other endpoints (`RC-41`).
    pub async fn dispatch_event(
        &self,
        tenant_id: Option<&str>,
        event_type: &str,
        payload: serde_json::Value,
    ) -> Result<Vec<WebhookDeliveryRecord>, WebhookError> {
        let payload_str = serde_json::to_string(&payload)
            .map_err(|e| WebhookError::Serialization(e.to_string()))?;
        let endpoints = self.matching_endpoints(tenant_id, event_type);
        let event_type = event_type.to_string();
        let clock = Arc::clone(&self.clock);

        let delivery_results: Vec<Result<WebhookDeliveryRecord, WebhookError>> =
            stream::iter(endpoints)
                .map(|endpoint| {
                    let event_type = event_type.clone();
                    let payload_str = payload_str.clone();
                    let clock = Arc::clone(&clock);
                    async move {
                        let now = clock.now();
                        let lease_until = now
                            + chrono::Duration::from_std(DEFAULT_WEBHOOK_CLAIM_LEASE)
                                .unwrap_or_default();
                        let mut record = WebhookDeliveryRecord {
                            id: rume_foundation::id::uuid_v4().to_string(),
                            endpoint_id: endpoint.id.clone(),
                            event_type,
                            payload: payload_str,
                            status: WebhookDeliveryStatus::InFlight,
                            attempt: 0,
                            next_attempt_at: Some(lease_until),
                            last_response: None,
                            lease_token: Some(rume_foundation::id::uuid_v4().to_string()),
                            created_at: now,
                            updated_at: now,
                        };
                        self.store.upsert(record.clone()).await?;
                        self.attempt_delivery(&endpoint, &mut record).await?;
                        Ok(record)
                    }
                })
                .buffer_unordered(MAX_CONCURRENT_WEBHOOK_FANOUT)
                .collect()
                .await;

        let mut results = Vec::with_capacity(delivery_results.len());
        for res in delivery_results {
            results.push(res?);
        }

        Ok(results)
    }

    /// Processes due pending deliveries up to `limit`, returning the count attempted.
    pub async fn process_due_deliveries(&self, limit: usize) -> Result<usize, WebhookError> {
        let due = self
            .store
            .claim_due(self.clock.now(), limit, DEFAULT_WEBHOOK_CLAIM_LEASE)
            .await?;
        let mut attempted = 0;

        for mut record in due {
            let Some(endpoint) = self.endpoint_by_id(&record.endpoint_id) else {
                let expected_lease = record.next_attempt_at;
                record.status = WebhookDeliveryStatus::Failed;
                record.next_attempt_at = None;
                record.last_response = Some("endpoint not registered".to_string());
                record.updated_at = self.clock.now();
                let _ = self.store.complete_delivery(record, expected_lease).await?;
                continue;
            };
            self.attempt_delivery(&endpoint, &mut record).await?;
            attempted += 1;
        }

        Ok(attempted)
    }

    async fn attempt_delivery(
        &self,
        endpoint: &WebhookEndpoint,
        record: &mut WebhookDeliveryRecord,
    ) -> Result<(), WebhookError> {
        // Why: capture the claim's lease timestamp BEFORE mutating `record.next_attempt_at`
        // so `complete_delivery` fences updates on BOTH `status == InFlight` AND this worker's
        // exact lease timestamp (`RC-02`).
        let expected_lease = record.next_attempt_at;
        // Why: a slow endpoint can outlive the claim lease. Keep it renewed while the
        // HTTP attempt runs so a peer never reclaims and double-delivers the webhook.
        let lease_guard = record.lease_token.clone().map(|token| {
            LeaseHeartbeatGuard::spawn_with_clock(
                WebhookLeaseRenewer {
                    store: Arc::clone(&self.store),
                    id: record.id.clone(),
                    token,
                    lease: DEFAULT_WEBHOOK_CLAIM_LEASE,
                },
                Arc::clone(&self.clock),
            )
        });
        let lost = lease_guard.as_ref().map(LeaseHeartbeatGuard::lost);
        let now = self.clock.now();
        let ts = u64::try_from(now.timestamp().max(0)).unwrap_or(0);
        let body = record.payload.as_bytes().to_vec();
        let sig = sign_webhook_payload(&endpoint.secret, ts, &body);

        let send_res = run_cancellable(
            self.transport
                .send(&endpoint.url, &sig, &record.event_type, &record.id, body),
            lost.as_ref(),
        )
        .await;
        let Some(send_res) = send_res else {
            tracing::warn!(
                delivery_id = %record.id,
                "Abandoned webhook delivery because its lease was lost"
            );
            return Ok(());
        };

        record.attempt = record.attempt.saturating_add(1);
        record.updated_at = self.clock.now();

        match send_res {
            Ok(resp) if (200..300).contains(&resp.status) => {
                record.status = WebhookDeliveryStatus::Delivered;
                record.next_attempt_at = None;
                record.last_response = Some(format!("HTTP {}", resp.status));
            }
            Ok(resp) => {
                record.last_response = Some(format!("HTTP {}", resp.status));
                self.schedule_retry_or_fail(record);
            }
            Err(err) => {
                record.last_response = Some(err.to_string());
                self.schedule_retry_or_fail(record);
            }
        }

        // Why: fence completion updates on `status == InFlight` AND `expected_lease` so a slow
        // worker whose claim lease expired cannot overwrite a record already reclaimed or
        // marked `Delivered` by another worker (`RC-02`).
        let updated = self
            .store
            .complete_delivery(record.clone(), expected_lease)
            .await?;
        if !updated {
            tracing::warn!(
                delivery_id = %record.id,
                "Skipped webhook delivery state update because record lease was superseded"
            );
        }
        Ok(())
    }

    fn schedule_retry_or_fail(&self, record: &mut WebhookDeliveryRecord) {
        if let Some(delay) = self.retry_policy.next_backoff(record.attempt) {
            let delta = chrono::Duration::from_std(delay).unwrap_or_default();
            record.status = WebhookDeliveryStatus::Pending;
            record.next_attempt_at = Some(self.clock.now() + delta);
        } else {
            record.status = WebhookDeliveryStatus::Failed;
            record.next_attempt_at = None;
        }
    }

    /// Builds an [`OutboxRelay`](crate::outbox::OutboxRelay) dispatcher closure that forwards
    /// global (`tenant_id = None`) outbox messages to this [`WebhookDispatcher`].
    ///
    /// For multi-tenant outbox delivery, use [`Self::outbox_dispatcher_with_tenant`].
    pub fn outbox_dispatcher(
        dispatcher: Arc<WebhookDispatcher>,
    ) -> impl Fn(&OutboxMessage) -> BoxFuture<'static, Result<(), OutboxError>> + Send + Sync + 'static
    {
        Self::outbox_dispatcher_with_tenant(dispatcher, |_| None)
    }

    /// Builds an [`OutboxRelay`](crate::outbox::OutboxRelay) dispatcher closure that extracts
    /// an optional `tenant_id` from each [`OutboxMessage`] and forwards the event to
    /// tenant-scoped endpoints registered on `dispatcher` (`RC-41`).
    pub fn outbox_dispatcher_with_tenant<F>(
        dispatcher: Arc<WebhookDispatcher>,
        tenant_extractor: F,
    ) -> impl Fn(&OutboxMessage) -> BoxFuture<'static, Result<(), OutboxError>> + Send + Sync + 'static
    where
        F: Fn(&OutboxMessage) -> Option<String> + Send + Sync + 'static,
    {
        let extractor = Arc::new(tenant_extractor);
        move |msg: &OutboxMessage| {
            let dispatcher = Arc::clone(&dispatcher);
            let tenant_id = extractor(msg);
            let event_type = msg.event_type.clone();
            let payload_bytes = msg.payload.clone();
            Box::pin(async move {
                let payload: serde_json::Value = serde_json::from_slice(&payload_bytes)
                    .map_err(|e| OutboxError::Dispatch(format!("invalid JSON payload: {e}")))?;
                dispatcher
                    .dispatch_event(tenant_id.as_deref(), &event_type, payload)
                    .await
                    .map(|_| ())
                    .map_err(|e| OutboxError::Dispatch(e.to_string()))
            })
        }
    }
}

/// Background [`Job`] payload for dispatching a webhook event via [`JobQueue`](crate::jobs::JobQueue).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookDeliveryJob {
    /// Optional tenant scope for multi-tenant webhook isolation.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Event type name.
    pub event_type: String,
    /// JSON payload to deliver.
    pub payload: serde_json::Value,
}

impl Job for WebhookDeliveryJob {
    const NAME: &'static str = "rume.webhook.deliver";
}

/// [`JobHandler`] that executes [`WebhookDeliveryJob`] via a [`WebhookDispatcher`].
#[derive(Debug, Clone)]
pub struct WebhookDeliveryJobHandler {
    dispatcher: Arc<WebhookDispatcher>,
}

impl WebhookDeliveryJobHandler {
    /// Creates a new [`WebhookDeliveryJobHandler`].
    pub fn new(dispatcher: Arc<WebhookDispatcher>) -> Self {
        Self { dispatcher }
    }
}

impl JobHandler<WebhookDeliveryJob> for WebhookDeliveryJobHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a JobContext,
        job: WebhookDeliveryJob,
    ) -> crate::jobs::BoxFuture<'a, Result<(), JobError>> {
        Box::pin(async move {
            self.dispatcher
                .dispatch_event(job.tenant_id.as_deref(), &job.event_type, job.payload)
                .await
                .map(|_| ())
                .map_err(|e| JobError::Retryable(e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use secrecy::SecretString;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::webhooks::InMemoryWebhookDeliveryStore;

    async fn spawn_raw_http_server(response: String) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}"), hits)
    }

    #[tokio::test]
    async fn reqwest_webhook_transport_rejects_ssrf_ips_by_default() {
        let transport = ReqwestWebhookTransport::try_new().expect("default webhook transport");
        for blocked in [
            "http://127.0.0.1:8080/hook",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/admin",
            "http://[::1]:8080/hook",
            "http://[fe80::1]/hook",
            "http://[fd00::1]/hook",
            "http://[::ffff:127.0.0.1]/hook",
            "http://[64:ff9b::a9fe:a9fe]/hook",
            "http://[::127.0.0.1]/hook",
            "http://0.1.2.3/hook",
            "http://198.18.0.1/hook",
            "https://localhost./hook",
            "http://localhost:9000/hook",
        ] {
            let err = transport
                .send(blocked, "t=1,v1=abc", "evt", "del-1", b"{}".to_vec())
                .await
                .expect_err(&format!("expected SSRF rejection for {blocked}"));
            assert!(
                matches!(err, WebhookError::Transport(ref msg) if msg.contains("SSRF")),
                "unexpected error for {blocked}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn reqwest_webhook_transport_rejects_redirects_without_following() {
        let (target_url, target_hits) =
            spawn_raw_http_server("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".into()).await;
        let redirect_resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {target_url}/metadata\r\nContent-Length: 0\r\n\r\n"
        );
        let (redir_url, redir_hits) = spawn_raw_http_server(redirect_resp).await;

        let transport = ReqwestWebhookTransport::builder()
            .allow_private_networks(true)
            .build()
            .expect("webhook transport");
        let err = transport
            .send(&redir_url, "t=1,v1=abc", "evt", "del-1", b"{}".to_vec())
            .await
            .expect_err("expected 302 redirect to be rejected");
        assert!(matches!(err, WebhookError::Transport(ref msg) if msg.contains("redirect")));
        assert_eq!(redir_hits.load(Ordering::SeqCst), 1);
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reqwest_webhook_transport_caps_response_body_to_4kib() {
        let big_body = "x".repeat(16 * 1024);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            big_body.len(),
            big_body
        );
        let (url, _) = spawn_raw_http_server(resp).await;

        let transport = ReqwestWebhookTransport::builder()
            .allow_private_networks(true)
            .build()
            .expect("webhook transport");
        let out = transport
            .send(&url, "t=1,v1=abc", "evt", "del-1", b"{}".to_vec())
            .await
            .expect("webhook delivery should succeed");
        assert_eq!(out.status, 200);
        let body = out.body.expect("body snippet present");
        assert_eq!(body.len(), MAX_WEBHOOK_RESPONSE_BYTES);
    }

    #[derive(Debug, Default)]
    struct CapturingTransport {
        urls: Mutex<Vec<String>>,
    }

    impl WebhookTransport for CapturingTransport {
        fn send<'a>(
            &'a self,
            url: &'a str,
            _signature_header: &'a str,
            _event_type: &'a str,
            _delivery_id: &'a str,
            _body: Vec<u8>,
        ) -> BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>> {
            self.urls.lock().unwrap().push(url.to_string());
            Box::pin(async {
                Ok(WebhookHttpResponse {
                    status: 200,
                    body: Some("ok".into()),
                })
            })
        }
    }

    #[tokio::test]
    async fn webhook_dispatcher_isolates_deliveries_by_tenant() {
        let store = Arc::new(InMemoryWebhookDeliveryStore::new());
        let transport = Arc::new(CapturingTransport::default());
        let dispatcher = WebhookDispatcher::new(store, transport.clone());

        dispatcher.register_endpoint(
            WebhookEndpoint::new(
                "ep-a",
                "https://tenant-a.example/hook",
                SecretString::from("secret-a".to_string()),
            )
            .with_tenant_id("tenant-a"),
        );
        dispatcher.register_endpoint(
            WebhookEndpoint::new(
                "ep-b",
                "https://tenant-b.example/hook",
                SecretString::from("secret-b".to_string()),
            )
            .with_tenant_id("tenant-b"),
        );
        dispatcher.register_endpoint(WebhookEndpoint::new(
            "ep-global",
            "https://global.example/hook",
            SecretString::from("secret-g".to_string()),
        ));

        let deliveries_a = dispatcher
            .dispatch_event(
                Some("tenant-a"),
                "invoice.paid",
                serde_json::json!({"id": "inv-1"}),
            )
            .await
            .expect("dispatch tenant-a");
        assert_eq!(deliveries_a.len(), 1);
        assert_eq!(deliveries_a[0].endpoint_id, "ep-a");
        assert_eq!(
            *transport.urls.lock().unwrap(),
            vec!["https://tenant-a.example/hook".to_string()]
        );

        let deliveries_global = dispatcher
            .dispatch_event(None, "invoice.paid", serde_json::json!({"id": "inv-2"}))
            .await
            .expect("dispatch global");
        assert_eq!(deliveries_global.len(), 1);
        assert_eq!(deliveries_global[0].endpoint_id, "ep-global");
    }

    #[tokio::test]
    async fn concurrent_process_due_deliveries_sends_each_delivery_once() {
        use std::collections::HashMap;
        use tokio::sync::Barrier;

        #[derive(Debug, Default)]
        struct SlowCountingTransport {
            counts: Mutex<HashMap<String, usize>>,
        }

        impl WebhookTransport for SlowCountingTransport {
            fn send<'a>(
                &'a self,
                _url: &'a str,
                _signature_header: &'a str,
                _event_type: &'a str,
                delivery_id: &'a str,
                _body: Vec<u8>,
            ) -> BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>> {
                let id = delivery_id.to_string();
                Box::pin(async move {
                    // Yield instead of sleeping: the barrier already proves the
                    // pollers overlap, and a real delay would only add wall time.
                    tokio::task::yield_now().await;
                    *self.counts.lock().unwrap().entry(id).or_insert(0) += 1;
                    Ok(WebhookHttpResponse {
                        status: 200,
                        body: Some("ok".into()),
                    })
                })
            }
        }

        let store = Arc::new(InMemoryWebhookDeliveryStore::new());
        let transport = Arc::new(SlowCountingTransport::default());
        let dispatcher = Arc::new(WebhookDispatcher::new(store.clone(), transport.clone()));
        dispatcher.register_endpoint(WebhookEndpoint::new(
            "ep-concurrent",
            "https://example.test/hook",
            SecretString::from("secret".to_string()),
        ));

        let now = rume_foundation::time::now();
        for i in 0..6 {
            store
                .upsert(WebhookDeliveryRecord {
                    id: format!("del-{i}"),
                    endpoint_id: "ep-concurrent".into(),
                    event_type: "order.paid".into(),
                    payload: format!(r#"{{"i":{i}}}"#),
                    status: WebhookDeliveryStatus::Pending,
                    attempt: 0,
                    next_attempt_at: Some(now - chrono::Duration::seconds(5)),
                    last_response: None,
                    lease_token: None,
                    created_at: now + chrono::Duration::milliseconds(i),
                    updated_at: now,
                })
                .await
                .expect("seed delivery");
        }

        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::with_capacity(4);
        for _ in 0..4 {
            let dispatcher = Arc::clone(&dispatcher);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                dispatcher
                    .process_due_deliveries(10)
                    .await
                    .expect("process_due_deliveries")
            }));
        }

        let mut total_attempted = 0usize;
        for h in handles {
            total_attempted += h.await.expect("task must not panic");
        }
        assert_eq!(total_attempted, 6);

        let counts = transport.counts.lock().unwrap();
        assert_eq!(counts.len(), 6);
        for i in 0..6 {
            let id = format!("del-{i}");
            assert_eq!(
                counts.get(&id).copied(),
                Some(1),
                "delivery {id} must be sent exactly once across 4 concurrent pollers"
            );
        }
    }

    async fn assert_stale_worker_fenced_while_reclaimer_in_flight(
        store: &dyn WebhookDeliveryStore,
    ) {
        let now = rume_foundation::time::now();
        let lease_a = Some(now - chrono::Duration::seconds(10));

        // Seed a record already claimed as InFlight by Worker A with an expired lease.
        let mut stale_a = WebhookDeliveryRecord {
            id: "del-stale-1".into(),
            endpoint_id: "ep-1".into(),
            event_type: "invoice.paid".into(),
            payload: r#"{"ok":true}"#.into(),
            status: WebhookDeliveryStatus::InFlight,
            attempt: 0,
            next_attempt_at: lease_a,
            last_response: None,
            lease_token: None,
            created_at: now - chrono::Duration::seconds(60),
            updated_at: now - chrono::Duration::seconds(60),
        };
        store.upsert(stale_a.clone()).await.unwrap();

        // Worker B reclaims after lease expiry and is actively InFlight with lease_b.
        let claimed = store
            .claim_due(now, 10, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        let mut worker_b = claimed.into_iter().next().unwrap();
        let lease_b = worker_b.next_attempt_at;
        assert_ne!(lease_a, lease_b);

        // Interleave: stale Worker A finishes with a 500 error WHILE Worker B is still InFlight.
        stale_a.status = WebhookDeliveryStatus::Pending;
        stale_a.attempt = 1;
        stale_a.next_attempt_at = Some(now + chrono::Duration::seconds(30));
        stale_a.last_response = Some("HTTP 500".into());
        assert!(
            !store.complete_delivery(stale_a, lease_a).await.unwrap(),
            "stale Worker A must not overwrite Worker B's active InFlight claim"
        );

        // Worker B finishes with 200 OK and marks Delivered using lease_b -> succeeds!
        worker_b.status = WebhookDeliveryStatus::Delivered;
        worker_b.attempt = 1;
        worker_b.next_attempt_at = None;
        worker_b.last_response = Some("HTTP 200".into());
        assert!(
            store.complete_delivery(worker_b, lease_b).await.unwrap(),
            "active Worker B must succeed with its matching lease"
        );

        let persisted = store.get("del-stale-1").await.unwrap().unwrap();
        assert_eq!(persisted.status, WebhookDeliveryStatus::Delivered);
        assert_eq!(persisted.last_response.as_deref(), Some("HTTP 200"));
    }

    #[tokio::test]
    async fn stale_worker_cannot_overwrite_in_flight_or_delivered_webhook_record() {
        let mem_store = InMemoryWebhookDeliveryStore::new();
        assert_stale_worker_fenced_while_reclaimer_in_flight(&mem_store).await;

        #[cfg(feature = "sqlite")]
        {
            use crate::webhooks::SqlWebhookDeliveryStore;
            use rume_data::persistence::{DatabaseConfig, SqliteBackend};

            let backend = Arc::new(
                SqliteBackend::new(&DatabaseConfig::new(":memory:"))
                    .await
                    .expect("sqlite memory"),
            );
            let sql_store = SqlWebhookDeliveryStore::from_migrated(backend)
                .await
                .expect("ensure_schema");
            assert_stale_worker_fenced_while_reclaimer_in_flight(&sql_store).await;
        }
    }
}
