//! NATS [`MessageBroker`] implementations via `async-nats`.
//!
//! [`CoreNatsBroker`] is core NATS: at-most-once, ephemeral delivery that is
//! not compatible with [`OutboxRelay`](crate::outbox::OutboxRelay), which needs a
//! durable broker. [`JetStreamBroker`] is the durable variant: publishes await a
//! server `PubAck` and messages survive with no connected subscribers.

use std::collections::BTreeMap;

use futures_util::StreamExt;

use crate::broker::{
    BoxFuture, BrokerConsumer, BrokerError, BrokerMessage, BrokerPublisher, DurableBroker,
    MessageBroker,
};

/// Core NATS-backed [`MessageBroker`] (at-most-once, ephemeral).
///
/// Not compatible with [`OutboxRelay`](crate::outbox::OutboxRelay): use
/// [`JetStreamBroker`] when a published message must survive with no
/// connected subscribers. It deliberately does not implement [`DurableBroker`].
///
/// ```compile_fail
/// use rume_messaging::broker::{CoreNatsBroker, DurableBroker};
/// fn require_durable<T: DurableBroker>() {}
/// require_durable::<CoreNatsBroker>();
/// ```
#[derive(Debug, Clone)]
pub struct CoreNatsBroker {
    client: async_nats::Client,
}

impl CoreNatsBroker {
    /// Wraps an existing `async_nats::Client`.
    pub fn new(client: async_nats::Client) -> Self {
        Self { client }
    }

    /// Connects to a NATS server at `url`.
    pub async fn connect(url: &str) -> Result<Self, BrokerError> {
        let client = async_nats::connect(url)
            .await
            .map_err(|e| BrokerError::Transport(e.to_string()))?;
        Ok(Self { client })
    }

    /// Returns a reference to the underlying `async_nats::Client`.
    pub fn client(&self) -> &async_nats::Client {
        &self.client
    }
}

#[derive(Debug)]
struct CoreNatsConsumer {
    subscriber: async_nats::Subscriber,
}

impl BrokerConsumer for CoreNatsConsumer {
    fn next_message(&mut self) -> BoxFuture<'_, Result<Option<BrokerMessage>, BrokerError>> {
        Box::pin(async move {
            match self.subscriber.next().await {
                Some(msg) => Ok(Some(BrokerMessage {
                    topic: msg.subject.to_string(),
                    payload: msg.payload.to_vec(),
                    headers: header_map(msg.headers),
                })),
                None => Ok(None),
            }
        })
    }
}

impl BrokerPublisher for CoreNatsBroker {
    fn publish(&self, message: BrokerMessage) -> BoxFuture<'_, Result<(), BrokerError>> {
        Box::pin(async move {
            if message.headers.is_empty() {
                self.client
                    .publish(message.topic, message.payload.into())
                    .await
                    .map_err(|e| BrokerError::Transport(e.to_string()))?;
            } else {
                let mut headers = async_nats::HeaderMap::new();
                for (key, value) in &message.headers {
                    headers.insert(key.as_str(), value.as_str());
                }
                self.client
                    .publish_with_headers(message.topic, headers, message.payload.into())
                    .await
                    .map_err(|e| BrokerError::Transport(e.to_string()))?;
            }
            // Why: `async_nats::Client::publish` only buffers into the outbound write
            // queue. Flushing ensures the NATS server has received the frame before
            // `OutboxRelay` marks the outbox row as published (`RC-11`).
            self.client
                .flush()
                .await
                .map_err(|e| BrokerError::Transport(e.to_string()))?;
            Ok(())
        })
    }
}

impl MessageBroker for CoreNatsBroker {
    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn BrokerConsumer>, BrokerError>> {
        Box::pin(async move {
            let subscriber = self
                .client
                .subscribe(topic.to_string())
                .await
                .map_err(|e| BrokerError::Transport(e.to_string()))?;
            Ok(Box::new(CoreNatsConsumer { subscriber }) as Box<dyn BrokerConsumer>)
        })
    }
}

/// Durable JetStream-backed [`MessageBroker`].
///
/// Every topic is mapped under one stream (`{stream}.{topic}`), so publishes
/// are persisted even with zero subscribers and consumers can explicitly ack or
/// nack deliveries.
#[derive(Debug, Clone)]
pub struct JetStreamBroker {
    context: async_nats::jetstream::Context,
    stream: String,
}

impl JetStreamBroker {
    /// Wraps a JetStream context and ensures the backing stream exists.
    pub async fn new(
        context: async_nats::jetstream::Context,
        stream: impl Into<String>,
    ) -> Result<Self, BrokerError> {
        let stream = stream.into();
        context
            .get_or_create_stream(async_nats::jetstream::stream::Config {
                name: stream.clone(),
                subjects: vec![format!("{stream}.>")],
                ..Default::default()
            })
            .await
            .map_err(|e| BrokerError::Transport(e.to_string()))?;
        Ok(Self { context, stream })
    }

    /// Connects to `url` and ensures the backing stream exists.
    pub async fn connect(url: &str, stream: impl Into<String>) -> Result<Self, BrokerError> {
        let client = async_nats::connect(url)
            .await
            .map_err(|e| BrokerError::Transport(e.to_string()))?;
        Self::new(async_nats::jetstream::new(client), stream).await
    }

    /// Returns the JetStream context.
    pub fn context(&self) -> &async_nats::jetstream::Context {
        &self.context
    }

    fn subject(&self, topic: &str) -> String {
        format!("{}.{topic}", self.stream)
    }
}

struct JetStreamConsumer {
    stream: async_nats::jetstream::consumer::pull::Stream,
    current: Option<async_nats::jetstream::Message>,
}

impl std::fmt::Debug for JetStreamConsumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JetStreamConsumer").finish_non_exhaustive()
    }
}

impl BrokerConsumer for JetStreamConsumer {
    fn next_message(&mut self) -> BoxFuture<'_, Result<Option<BrokerMessage>, BrokerError>> {
        Box::pin(async move {
            match self.stream.next().await {
                Some(Ok(message)) => {
                    let headers = header_map(message.message.headers.clone());
                    let topic = message
                        .message
                        .subject
                        .to_string()
                        .split_once('.')
                        .map(|(_, topic)| topic.to_string())
                        .unwrap_or_else(|| message.message.subject.to_string());
                    let payload = message.message.payload.to_vec();
                    self.current = Some(message);
                    Ok(Some(BrokerMessage {
                        topic,
                        payload,
                        headers,
                    }))
                }
                Some(Err(err)) => Err(BrokerError::Transport(err.to_string())),
                None => Ok(None),
            }
        })
    }

    fn ack(&mut self) -> BoxFuture<'_, Result<(), BrokerError>> {
        Box::pin(async move {
            if let Some(message) = self.current.take() {
                message
                    .ack()
                    .await
                    .map_err(|e| BrokerError::Transport(e.to_string()))?;
            }
            Ok(())
        })
    }

    fn nack(&mut self, requeue: bool) -> BoxFuture<'_, Result<(), BrokerError>> {
        Box::pin(async move {
            if let Some(message) = self.current.take() {
                let kind = if requeue {
                    async_nats::jetstream::AckKind::Nak(None)
                } else {
                    async_nats::jetstream::AckKind::Term
                };
                message
                    .ack_with(kind)
                    .await
                    .map_err(|e| BrokerError::Transport(e.to_string()))?;
            }
            Ok(())
        })
    }
}

impl BrokerPublisher for JetStreamBroker {
    fn publish(&self, message: BrokerMessage) -> BoxFuture<'_, Result<(), BrokerError>> {
        Box::pin(async move {
            let subject = self.subject(&message.topic);
            let ack = if message.headers.is_empty() {
                self.context.publish(subject, message.payload.into()).await
            } else {
                let mut headers = async_nats::HeaderMap::new();
                for (key, value) in &message.headers {
                    headers.insert(key.as_str(), value.as_str());
                }
                self.context
                    .publish_with_headers(subject, headers, message.payload.into())
                    .await
            }
            .map_err(|e| BrokerError::Transport(e.to_string()))?;
            // Why: awaiting the PubAck is what makes the publish durable; without
            // it the relay could mark the outbox row done before JetStream stored it.
            ack.await
                .map_err(|e| BrokerError::Transport(e.to_string()))?;
            Ok(())
        })
    }
}

impl MessageBroker for JetStreamBroker {
    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn BrokerConsumer>, BrokerError>> {
        Box::pin(async move {
            let subject = self.subject(topic);
            let stream = self
                .context
                .get_stream(&self.stream)
                .await
                .map_err(|e| BrokerError::Transport(e.to_string()))?;
            // Why: a durable consumer per topic keeps the ack floor across
            // reconnects, so redelivery only happens for unacked messages.
            let consumer_name = format!("rume-{}", sanitize(&subject));
            let consumer = stream
                .get_or_create_consumer(
                    &consumer_name,
                    async_nats::jetstream::consumer::pull::Config {
                        durable_name: Some(consumer_name.clone()),
                        ack_policy: async_nats::jetstream::consumer::AckPolicy::Explicit,
                        filter_subject: subject,
                        deliver_policy: async_nats::jetstream::consumer::DeliverPolicy::All,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| BrokerError::Transport(e.to_string()))?;
            let stream = consumer
                .messages()
                .await
                .map_err(|e| BrokerError::Transport(e.to_string()))?;
            Ok(Box::new(JetStreamConsumer {
                stream,
                current: None,
            }) as Box<dyn BrokerConsumer>)
        })
    }
}

impl DurableBroker for JetStreamBroker {}

/// Builds a JetStream-safe name that stays unique per subject.
///
/// Why: plain character replacement mapped `a.b` and `a-b` to the same
/// durable consumer. Keep a readable prefix and append a hash of the exact
/// subject so distinct subjects can never collide.
fn sanitize(subject: &str) -> String {
    use sha2::Digest as _;
    let readable: String = subject
        .chars()
        .take(64)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let digest = sha2::Sha256::digest(subject.as_bytes());
    format!("{readable}-{}", hex::encode(&digest[..8]))
}

fn header_map(headers: Option<async_nats::HeaderMap>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(headers) = headers {
        for (name, values) in headers.iter() {
            if let Some(first) = values.iter().next() {
                map.insert(name.to_string(), first.to_string());
            }
        }
    }
    map
}

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize;

    #[test]
    fn sanitized_names_are_injective() {
        for (a, b) in [("a.b", "a-b"), ("a.b", "a_b"), ("x/y", "x-y")] {
            assert_ne!(sanitize(a), sanitize(b), "{a} and {b} must not collide");
        }
        assert_eq!(sanitize("a.b"), sanitize("a.b"));
        assert!(
            sanitize(&"long.".repeat(40))
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        );
    }
}
