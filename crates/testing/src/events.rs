//! In-memory event bus test double with assertion harness.

use std::any::{Any, TypeId};
use std::fmt::Debug;
use std::sync::{Arc, RwLock};

use rume_messaging::events::{Event, EventBus, EventHandler, EventObserver};

/// Representation of a captured event recorded by [`TestEventBus`].
pub type RecordedEvent = (TypeId, &'static str, Arc<dyn Any + Send + Sync>);

#[derive(Clone)]
struct RecordingObserver {
    recorded: Arc<RwLock<Vec<RecordedEvent>>>,
}

impl EventObserver for RecordingObserver {
    fn record(
        &self,
        event_type: TypeId,
        type_name: &'static str,
        event: Arc<dyn Any + Send + Sync>,
    ) {
        if let Ok(mut recorded) = self.recorded.write() {
            recorded.push((event_type, type_name, event));
        }
    }
}

/// An in-memory test double for [`EventBus`] that records all published events for assertions.
///
/// Recording is installed as an [`EventObserver`] on the bus, so it also captures
/// events published through [`EventBus`] clones (for example, a handler that only
/// holds `Arc<EventBus>`). Use [`TestEventBus::attach`] to observe an existing bus.
#[derive(Clone)]
pub struct TestEventBus {
    inner: EventBus,
    recorded: Arc<RwLock<Vec<RecordedEvent>>>,
}

impl Default for TestEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl Debug for TestEventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.recorded.read().map(|r| r.len()).unwrap_or(0);
        f.debug_struct("TestEventBus")
            .field("recorded_events_count", &count)
            .finish()
    }
}

impl TestEventBus {
    /// Creates a new empty test event bus with recording enabled.
    pub fn new() -> Self {
        let inner = EventBus::new();
        let recorded = Arc::new(RwLock::new(Vec::new()));
        inner.set_event_observer(Some(Arc::new(RecordingObserver {
            recorded: Arc::clone(&recorded),
        })));
        Self { inner, recorded }
    }

    /// Access the underlying [`EventBus`].
    pub fn bus(&self) -> &EventBus {
        &self.inner
    }

    /// Installs this test double's recorder on `bus`, capturing every event it publishes.
    pub fn attach(&self, bus: &EventBus) {
        bus.set_event_observer(Some(Arc::new(RecordingObserver {
            recorded: Arc::clone(&self.recorded),
        })));
    }

    /// Subscribes a handler to an event type.
    pub fn subscribe<E: Event, H: EventHandler<E>>(&self, handler: H) {
        self.inner.subscribe(handler);
    }

    /// Dispatches an event synchronously, recording it in the test log.
    pub async fn publish_sync<E: Event>(
        &self,
        event: &E,
    ) -> Result<usize, rume_messaging::events::EventError> {
        self.inner.publish_sync(event).await
    }

    /// Dispatches an event asynchronously, recording it in the test log.
    pub fn publish_async<E: Event>(&self, event: E) -> usize {
        self.inner.publish_async(event)
    }

    /// Waits for every in-flight asynchronous delivery to finish.
    pub async fn drain_async(&self) {
        self.inner.drain().await;
    }

    /// Asserts that at least one event of type `E` was published, returning all published instances.
    pub fn assert_published<E: Event>(&self) -> Vec<E> {
        let events = self.published::<E>();
        assert!(
            !events.is_empty(),
            "expected at least one '{}' event to be published, but none were recorded",
            E::TYPE
        );
        events
    }

    /// Asserts that exactly `expected` events of type `E` were published.
    pub fn assert_published_count<E: Event>(&self, expected: usize) {
        let count = self.published::<E>().len();
        assert_eq!(
            count,
            expected,
            "expected {} '{}' events, but found {}",
            expected,
            E::TYPE,
            count
        );
    }

    /// Asserts that no event of type `E` was published.
    pub fn assert_not_published<E: Event>(&self) {
        let events = self.published::<E>();
        assert!(
            events.is_empty(),
            "expected no '{}' events, but found {}",
            E::TYPE,
            events.len()
        );
    }

    /// Returns whether any events of type `E` have been published.
    pub fn has_published<E: Event>(&self) -> bool {
        !self.published::<E>().is_empty()
    }

    /// Retrieves all published events of type `E`.
    pub fn published<E: Event>(&self) -> Vec<E> {
        if let Ok(recorded) = self.recorded.read() {
            recorded
                .iter()
                .filter(|(tid, _, _)| *tid == TypeId::of::<E>())
                .filter_map(|(_, _, arc)| arc.downcast_ref::<E>().cloned())
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Clears all recorded events from the test log.
    pub fn clear(&self) {
        if let Ok(mut recorded) = self.recorded.write() {
            recorded.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct OrderCreated {
        order_id: String,
        amount: u64,
    }

    impl Event for OrderCreated {
        const TYPE: &'static str = "orders.created";
    }

    #[tokio::test]
    async fn test_event_bus_assert_published() {
        let bus = TestEventBus::new();
        bus.publish_sync(&OrderCreated {
            order_id: "order-1".into(),
            amount: 100,
        })
        .await
        .unwrap();

        assert!(bus.has_published::<OrderCreated>());
        bus.assert_published_count::<OrderCreated>(1);
        let events = bus.assert_published::<OrderCreated>();
        assert_eq!(events[0].order_id, "order-1");

        bus.clear();
        assert!(!bus.has_published::<OrderCreated>());
        bus.assert_not_published::<OrderCreated>();
    }

    #[tokio::test]
    async fn attach_captures_events_from_an_existing_bus() {
        let bus = TestEventBus::new();
        let shared = Arc::new(EventBus::new());
        bus.attach(&shared);

        // A handler that only knows about the plain bus still gets recorded.
        let publisher = Arc::clone(&shared);
        publisher.publish_async(OrderCreated {
            order_id: "order-2".into(),
            amount: 5,
        });
        shared.drain().await;

        let events = bus.assert_published::<OrderCreated>();
        assert_eq!(events[0].order_id, "order-2");
    }
}
