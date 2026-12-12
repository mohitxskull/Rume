//! Polling retry service for due webhook deliveries.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rume_foundation::runtime::{BoxFuture, RuntimeError, RuntimeHandle, RuntimeService};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::dispatcher::WebhookDispatcher;

/// Tuning for [`WebhookRetryService`].
#[derive(Debug, Clone)]
pub struct WebhookRetryConfig {
    /// How often to poll for due deliveries.
    pub poll_interval: Duration,
    /// Maximum deliveries claimed per poll.
    pub batch_size: usize,
    /// Maximum concurrent delivery batches.
    pub concurrency: usize,
}

impl Default for WebhookRetryConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(1),
            batch_size: 50,
            concurrency: 4,
        }
    }
}

/// Background service that retries due webhook deliveries.
///
/// Each poll runs [`WebhookDispatcher::process_due_deliveries`] under a bounded
/// semaphore. The dispatcher renews each delivery's lease while its HTTP
/// attempt is in flight, so a slow endpoint cannot outlive its claim. Shutdown
/// stops polling and drains in-flight batches before returning.
#[derive(Debug)]
pub struct WebhookRetryService {
    dispatcher: Arc<WebhookDispatcher>,
    config: WebhookRetryConfig,
    shutdown: Mutex<Option<watch::Sender<bool>>>,
}

impl WebhookRetryService {
    /// Creates a retry service with the default configuration.
    pub fn new(dispatcher: Arc<WebhookDispatcher>) -> Self {
        Self::with_config(dispatcher, WebhookRetryConfig::default())
    }

    /// Creates a retry service with explicit tuning.
    pub fn with_config(dispatcher: Arc<WebhookDispatcher>, config: WebhookRetryConfig) -> Self {
        Self {
            dispatcher,
            config,
            shutdown: Mutex::new(None),
        }
    }

    /// Returns the service configuration.
    pub fn config(&self) -> &WebhookRetryConfig {
        &self.config
    }
}

impl RuntimeService for WebhookRetryService {
    fn name(&self) -> &'static str {
        "webhook-retry"
    }

    fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
        Box::pin(async move {
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            *self
                .shutdown
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(shutdown_tx.clone());
            let dispatcher = Arc::clone(&self.dispatcher);
            let config = self.config.clone();
            let task = tokio::spawn(async move {
                run_retry_loop(dispatcher, config, shutdown_rx).await;
            });
            Ok(RuntimeHandle::new("webhook-retry", move |timeout| {
                Box::pin(async move {
                    let _ = shutdown_tx.send(true);
                    match tokio::time::timeout(timeout, task).await {
                        Ok(Ok(())) => true,
                        Ok(Err(err)) => {
                            tracing::warn!(error = %err, "webhook retry task panicked");
                            false
                        }
                        Err(_) => {
                            tracing::warn!("webhook retry service did not drain in time");
                            false
                        }
                    }
                })
            }))
        })
    }
}

async fn run_retry_loop(
    dispatcher: Arc<WebhookDispatcher>,
    config: WebhookRetryConfig,
    mut shutdown: watch::Receiver<bool>,
) {
    let semaphore = Arc::new(tokio::sync::Semaphore::new(config.concurrency.max(1)));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(config.poll_interval) => {
                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    continue;
                };
                let dispatcher = Arc::clone(&dispatcher);
                let batch = config.batch_size;
                tasks.spawn(async move {
                    let _permit = permit;
                    dispatcher.process_due_deliveries(batch).await
                });
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                report(result);
            }
        }
    }

    // Graceful drain: finish batches already in flight.
    while let Some(result) = tasks.join_next().await {
        report(result);
    }
}

fn report(result: Result<Result<usize, super::WebhookError>, tokio::task::JoinError>) {
    match result {
        Ok(Ok(attempted)) => {
            if attempted > 0 {
                tracing::debug!(attempted, "retried webhook deliveries");
            }
        }
        Ok(Err(err)) => tracing::warn!(error = %err, "webhook retry batch failed"),
        Err(err) => tracing::warn!(error = %err, "webhook retry task panicked"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use secrecy::SecretString;

    use super::*;
    use crate::jobs::RetryPolicy;
    use crate::webhooks::dispatcher::{WebhookHttpResponse, WebhookTransport};
    use crate::webhooks::store::{
        InMemoryWebhookDeliveryStore, WebhookDeliveryStatus, WebhookDeliveryStore,
    };
    use crate::webhooks::{WebhookEndpoint, WebhookError};
    use rume_foundation::runtime::RuntimeService;

    #[derive(Debug, Default)]
    struct FlakyTransport {
        calls: AtomicUsize,
        sent: tokio::sync::Notify,
    }

    impl FlakyTransport {
        /// Waits until `send` has been called `expected` times.
        ///
        /// `Notify` stores a permit per `notify_one`, so a send that lands
        /// between the counter check and `notified()` cannot be missed.
        async fn wait_for_calls(&self, expected: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.calls.load(Ordering::SeqCst) < expected {
                    self.sent.notified().await;
                }
            })
            .await
            .expect("webhook transport was not called the expected number of times");
        }
    }

    impl WebhookTransport for FlakyTransport {
        fn send<'a>(
            &'a self,
            _url: &'a str,
            _signature_header: &'a str,
            _event_type: &'a str,
            _delivery_id: &'a str,
            _body: Vec<u8>,
        ) -> crate::outbox::repository::BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>>
        {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            self.sent.notify_one();
            Box::pin(async move {
                Ok(WebhookHttpResponse {
                    status: if attempt == 0 { 503 } else { 200 },
                    body: None,
                })
            })
        }
    }

    #[derive(Debug, Default)]
    struct AlwaysFailingTransport;

    impl WebhookTransport for AlwaysFailingTransport {
        fn send<'a>(
            &'a self,
            _url: &'a str,
            _signature_header: &'a str,
            _event_type: &'a str,
            _delivery_id: &'a str,
            _body: Vec<u8>,
        ) -> crate::outbox::repository::BoxFuture<'a, Result<WebhookHttpResponse, WebhookError>>
        {
            Box::pin(async move {
                Ok(WebhookHttpResponse {
                    status: 500,
                    body: None,
                })
            })
        }
    }

    #[tokio::test]
    async fn exhausted_webhook_retries_fail_the_delivery_exactly_once() {
        let store = Arc::new(InMemoryWebhookDeliveryStore::new());
        let transport = Arc::new(AlwaysFailingTransport);
        let dispatcher = WebhookDispatcher::new(store.clone(), transport).with_retry_policy(
            RetryPolicy::default()
                .with_max_attempts(2)
                .with_initial_backoff(Duration::from_millis(10))
                .with_max_backoff(Duration::from_millis(10)),
        );
        dispatcher.register_endpoint(WebhookEndpoint::new(
            "ep-1",
            "https://example.test/hook",
            SecretString::from("secret".to_string()),
        ));

        let delivered = dispatcher
            .dispatch_event(None, "order.created", serde_json::json!({"id": 1}))
            .await
            .expect("dispatch");
        let id = delivered[0].id.clone();

        // The first attempt failed and scheduled a retry with the configured
        // backoff instead of retrying immediately.
        let mut due = store.get(&id).await.unwrap().unwrap();
        assert_eq!(due.attempt, 1);
        assert_eq!(due.status, WebhookDeliveryStatus::Pending);
        let scheduled = due.next_attempt_at.expect("retry scheduled");
        assert!(
            scheduled >= rume_foundation::time::now() + chrono::Duration::milliseconds(5),
            "retry must wait for the backoff, got {scheduled}"
        );

        // Expedite the retry and run the due sweep.
        due.next_attempt_at = Some(rume_foundation::time::now() - chrono::Duration::seconds(1));
        store.upsert(due).await.unwrap();
        assert_eq!(
            dispatcher
                .process_due_deliveries(10)
                .await
                .expect("retry sweep"),
            1
        );

        let failed = store.get(&id).await.unwrap().unwrap();
        assert_eq!(failed.status, WebhookDeliveryStatus::Failed);
        assert_eq!(failed.attempt, 2);
        assert!(failed.next_attempt_at.is_none());

        // Exhaustion is terminal: a second sweep attempts nothing.
        assert_eq!(
            dispatcher
                .process_due_deliveries(10)
                .await
                .expect("second sweep"),
            0
        );
    }

    #[tokio::test]
    async fn failed_webhook_delivery_retried_by_retry_service() {
        let store = Arc::new(InMemoryWebhookDeliveryStore::new());
        let transport = Arc::new(FlakyTransport::default());
        let dispatcher = Arc::new(
            WebhookDispatcher::new(store.clone(), transport.clone()).with_retry_policy(
                RetryPolicy::default()
                    .with_max_attempts(3)
                    .with_initial_backoff(Duration::from_millis(10))
                    .with_max_backoff(Duration::from_millis(20)),
            ),
        );
        dispatcher.register_endpoint(WebhookEndpoint::new(
            "ep-1",
            "https://example.test/hook",
            SecretString::from("secret".to_string()),
        ));

        let delivered = dispatcher
            .dispatch_event(None, "order.created", serde_json::json!({"id": 1}))
            .await
            .expect("dispatch");
        assert_eq!(delivered[0].status, WebhookDeliveryStatus::Pending);

        // The failed attempt scheduled the next try with the initial backoff
        // instead of retrying immediately.
        let mut due = store.get(&delivered[0].id).await.unwrap().unwrap();
        assert_eq!(due.attempt, 1);
        assert_eq!(due.status, WebhookDeliveryStatus::Pending);
        let scheduled = due.next_attempt_at.expect("retry must be scheduled");
        assert!(
            scheduled >= due.updated_at + chrono::Duration::milliseconds(5),
            "retry must wait for the initial backoff: scheduled {scheduled}, updated {}",
            due.updated_at
        );
        assert!(
            scheduled <= rume_foundation::time::now() + chrono::Duration::milliseconds(20),
            "retry must not exceed the configured max backoff: {scheduled}"
        );

        // Make the retry due now instead of waiting for the backoff.
        due.next_attempt_at = Some(rume_foundation::time::now() - chrono::Duration::seconds(1));
        store.upsert(due).await.unwrap();

        let service = WebhookRetryService::with_config(
            dispatcher,
            WebhookRetryConfig {
                poll_interval: Duration::from_millis(10),
                batch_size: 10,
                concurrency: 2,
            },
        );
        let handle = service.start().await.expect("start retry service");

        // Wait for the retry (the transport's second call) instead of polling
        // the store on a timer.
        transport.wait_for_calls(2).await;
        assert!(handle.shutdown(Duration::from_secs(5)).await);

        let record = store.get(&delivered[0].id).await.unwrap().unwrap();
        assert_eq!(
            record.status,
            WebhookDeliveryStatus::Delivered,
            "retry service must redeliver a failed webhook"
        );
        assert_eq!(transport.calls.load(Ordering::SeqCst), 2);
    }
}
