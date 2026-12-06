//! Live NATS / RabbitMQ broker checks (T-ADD-03).
//!
//! Owned by a single task so parallel work never edits the same container file.
//!
//! Each broker gets exactly one shared container per test process (see
//! `crate::common::containers`). Individual tests isolate themselves with
//! unique subjects / queues, and every wait is bounded with `tokio::time::timeout`
//! or a bounded poll loop so a broken broker fails the test instead of hanging it.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use rume::broker::BrokerMessage;

use crate::common;

/// Upper bound for any single broker round trip. Generous enough for a cold
/// container on loaded CI, but still finite so a lost message fails fast.
const ROUND_TRIP_TIMEOUT: Duration = Duration::from_secs(20);

/// Awaits `future`, panicking with `label` if it does not finish in time.
async fn within<F, T>(label: &str, future: F) -> T
where
    F: Future<Output = T>,
{
    match tokio::time::timeout(ROUND_TRIP_TIMEOUT, future).await {
        Ok(value) => value,
        Err(_) => panic!("timed out after {ROUND_TRIP_TIMEOUT:?} waiting for {label}"),
    }
}

fn unique_name(prefix: &str) -> String {
    format!("{prefix}.{}", uuid::Uuid::new_v4().simple())
}

// ─── NATS ────────────────────────────────────────────────────────────────────

#[cfg(feature = "nats")]
mod nats {
    use super::*;
    use rume::broker::{BrokerPublisher, CoreNatsBroker, MessageBroker};

    #[tokio::test]
    async fn nats_publish_subscribe_round_trip_with_and_without_headers() {
        let url = common::containers::nats_base_url().await;
        let broker = CoreNatsBroker::connect(&url)
            .await
            .expect("connect to nats");
        let subject = unique_name("rume.test.nats");

        let mut consumer = broker.subscribe(&subject).await.expect("subscribe");
        // Why: `subscribe` only enqueues the SUB command. Flushing guarantees the
        // server has registered the subscription before the publishes below, so
        // the test never relies on a sleep or on publish-before-subscribe luck.
        broker
            .client()
            .flush()
            .await
            .expect("flush subscription to server");

        let mut headers = BTreeMap::new();
        headers.insert("event_type".to_string(), "created".to_string());
        broker
            .publish(BrokerMessage {
                topic: subject.clone(),
                payload: b"nats-with-headers".to_vec(),
                headers,
            })
            .await
            .expect("publish with headers");

        let with_headers = within("nats message with headers", consumer.next_message())
            .await
            .expect("next_message")
            .expect("message present");
        assert_eq!(with_headers.topic, subject.as_str());
        assert_eq!(with_headers.payload, b"nats-with-headers");
        assert_eq!(
            with_headers.headers.get("event_type").map(String::as_str),
            Some("created"),
            "NATS headers must round-trip through the broker"
        );

        // Exercise the no-header publish branch too: `publish` still flushes.
        broker
            .publish(BrokerMessage {
                topic: subject.clone(),
                payload: b"nats-no-headers".to_vec(),
                headers: BTreeMap::new(),
            })
            .await
            .expect("publish without headers");

        let without_headers = within("nats message without headers", consumer.next_message())
            .await
            .expect("next_message")
            .expect("message present");
        assert_eq!(without_headers.payload, b"nats-no-headers");
        assert!(
            without_headers.headers.is_empty(),
            "no headers were published, so none should arrive"
        );
    }

    #[tokio::test]
    async fn jetstream_delivers_message_published_with_zero_subscribers() {
        use std::time::Duration;

        use rume::broker::{BrokerPublisher, JetStreamBroker, MessageBroker};

        let url = common::containers::nats_base_url().await;
        // A fresh stream per test so a durable consumer never replays old data.
        let stream = format!("rume{}", uuid::Uuid::new_v4().simple());
        let broker = JetStreamBroker::connect(&url, stream)
            .await
            .expect("connect to jetstream");
        let topic = unique_name("rume.test.jetstream");

        broker
            .publish(BrokerMessage {
                topic: topic.clone(),
                payload: b"persisted-before-subscribe".to_vec(),
                headers: BTreeMap::new(),
            })
            .await
            .expect("publish with no subscribers");

        let mut consumer = broker.subscribe(&topic).await.expect("subscribe");
        let message = tokio::time::timeout(Duration::from_secs(10), consumer.next_message())
            .await
            .expect("jetstream delivery timed out")
            .expect("next message")
            .expect("message");
        assert_eq!(message.payload, b"persisted-before-subscribe");
        assert_eq!(message.topic, topic);
        consumer.ack().await.expect("ack");
    }
}

// ─── RabbitMQ ───────────────────────────────────────────────────────────────

#[cfg(feature = "rabbitmq")]
mod rabbitmq {
    use super::*;
    use rume::broker::{BrokerPublisher, MessageBroker, RabbitMqBroker};

    #[tokio::test]
    async fn rabbitmq_publish_subscribe_ack_round_trip() {
        let uri = common::containers::rabbitmq_base_url().await;
        let broker = RabbitMqBroker::connect(&uri)
            .await
            .expect("connect to rabbitmq");
        let queue = unique_name("rume_test_rabbitmq");

        // Subscribe first: `subscribe` declares the queue, so a publish that
        // races ahead of a consumer can never be silently dropped.
        let mut consumer = broker.subscribe(&queue).await.expect("subscribe");

        let mut headers = BTreeMap::new();
        headers.insert("event_type".to_string(), "created".to_string());
        broker
            .publish(BrokerMessage {
                topic: queue.clone(),
                payload: b"rabbitmq-payload".to_vec(),
                headers,
            })
            .await
            .expect("publish (waits for publisher confirm)");

        let message = within("rabbitmq message", consumer.next_message())
            .await
            .expect("next_message")
            .expect("message present");
        assert_eq!(message.topic, queue);
        assert_eq!(message.payload, b"rabbitmq-payload");
        assert_eq!(
            message.headers.get("event_type").map(String::as_str),
            Some("created"),
            "RabbitMQ LongString headers must round-trip through the broker"
        );

        // Deliveries are only acked explicitly by the caller.
        consumer.ack().await.expect("ack delivery");
    }

    #[tokio::test]
    async fn rabbitmq_reconnects_after_connection_drop_and_still_confirms_publishes() {
        let uri = common::containers::rabbitmq_base_url().await;
        let broker = RabbitMqBroker::connect(&uri)
            .await
            .expect("connect to rabbitmq");
        let queue = unique_name("rume_test_rabbitmq_reconnect");

        // Warm up the broker: declare the queue and prove one confirmed round trip.
        let mut consumer = broker.subscribe(&queue).await.expect("subscribe");
        broker
            .publish(BrokerMessage {
                topic: queue.clone(),
                payload: b"before-drop".to_vec(),
                headers: BTreeMap::new(),
            })
            .await
            .expect("initial publish");
        let first = within("initial rabbitmq message", consumer.next_message())
            .await
            .expect("next_message")
            .expect("message present");
        assert_eq!(first.payload, b"before-drop");
        consumer.ack().await.expect("ack initial delivery");

        // Drop the underlying connection out from under the broker. `connect`
        // recorded the URI, so the next operation must transparently reconnect.
        let connection = broker.connection().await.expect("current connection");
        within(
            "closing rabbitmq connection",
            // `ReplyCode` is a `u16` alias and `ShortString` is inferred from the
            // second argument, so the test needs no direct `lapin` dependency.
            connection.close(200, "test drop".into()),
        )
        .await
        .expect("close connection");

        // Bounded poll (no unbounded wait) until the broker reports a live
        // connection again. The whole loop is wrapped in a timeout so a stuck
        // reconnect attempt fails the test instead of hanging it.
        let reconnected = within("rabbitmq reconnect", async {
            for _ in 0..200 {
                if let Ok(connection) = broker.connection().await
                    && connection.status().connected()
                {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        })
        .await;
        assert!(
            reconnected,
            "RabbitMqBroker did not reconnect within 10s after the connection was dropped"
        );

        // Publishing after the drop must go through the reconnect path and still
        // wait for a publisher confirm.
        broker
            .publish(BrokerMessage {
                topic: queue.clone(),
                payload: b"after-reconnect".to_vec(),
                headers: BTreeMap::new(),
            })
            .await
            .expect("publish after reconnect");

        let mut consumer = broker
            .subscribe(&queue)
            .await
            .expect("subscribe after reconnect");
        let second = within("rabbitmq message after reconnect", consumer.next_message())
            .await
            .expect("next_message")
            .expect("message present");
        assert_eq!(second.payload, b"after-reconnect");
        consumer.ack().await.expect("ack after reconnect");
    }
}
