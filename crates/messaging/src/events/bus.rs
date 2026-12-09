//! In-process typed event bus with synchronous dispatch and asynchronous background delivery.

use futures_util::FutureExt;
use std::any::{Any, TypeId};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, RwLock};
use tracing::Instrument;

use crate::events::error::EventError;
use crate::events::event::{BoxFuture, ErasedEventListener, Event, EventHandler};

/// Default cap on concurrently running asynchronous event deliveries.
pub const DEFAULT_MAX_INFLIGHT_ASYNC_EVENTS: usize = 1024;

/// Observer notified for every event published through an [`EventBus`].
///
/// Installed with [`EventBus::set_event_observer`]. Production buses leave it
/// unset, so recording costs one read lock returning `None`; test doubles such
/// as `rume_testing::TestEventBus` install an observer to capture events.
pub trait EventObserver: Send + Sync + 'static {
    /// Records one published event.
    fn record(
        &self,
        event_type: TypeId,
        type_name: &'static str,
        event: Arc<dyn Any + Send + Sync>,
    );
}

/// An in-process event bus enabling decoupled inter-module communication.
#[derive(Clone)]
pub struct EventBus {
    subscribers: Arc<RwLock<BTreeMap<TypeId, Vec<ErasedEventListener>>>>,
    async_tasks: Arc<std::sync::Mutex<tokio::task::JoinSet<()>>>,
    async_permits: Arc<tokio::sync::Semaphore>,
    observer: Arc<RwLock<Option<Arc<dyn EventObserver>>>>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.subscribers.read().map(|s| s.len()).unwrap_or(0);
        let in_flight = self
            .async_tasks
            .lock()
            .map(|tasks| tasks.len())
            .unwrap_or(0);
        f.debug_struct("EventBus")
            .field("subscribed_event_types", &count)
            .field("in_flight_async_deliveries", &in_flight)
            .finish()
    }
}

impl EventBus {
    /// Creates a new empty event bus.
    pub fn new() -> Self {
        Self::with_max_inflight_async(DEFAULT_MAX_INFLIGHT_ASYNC_EVENTS)
    }

    /// Creates an empty event bus with a custom bound on concurrent async deliveries.
    pub fn with_max_inflight_async(max_inflight: usize) -> Self {
        Self {
            subscribers: Arc::new(RwLock::new(BTreeMap::new())),
            async_tasks: Arc::new(std::sync::Mutex::new(tokio::task::JoinSet::new())),
            async_permits: Arc::new(tokio::sync::Semaphore::new(max_inflight.max(1))),
            observer: Arc::new(RwLock::new(None)),
        }
    }

    /// Installs (or clears) the observer notified for every published event.
    ///
    /// The observer is shared by all clones of this bus.
    pub fn set_event_observer(&self, observer: Option<Arc<dyn EventObserver>>) {
        if let Ok(mut slot) = self.observer.write() {
            *slot = observer;
        }
    }

    /// Notifies the installed observer, if any, about `event`.
    pub fn record<E: Event>(&self, event: &E) {
        // Why: single read returning `None` in production keeps the hot path
        // effectively free; clone the Arc before dropping the guard so the
        // observer callback never runs under the lock.
        let observer = self.observer.read().ok().and_then(|slot| slot.clone());
        if let Some(observer) = observer {
            observer.record(TypeId::of::<E>(), E::TYPE, Arc::new(event.clone()));
        }
    }

    /// Waits for every in-flight asynchronous delivery to finish.
    ///
    /// Call this from shutdown hooks: unlike the old fire-and-forget `tokio::spawn`, pending
    /// listener work is owned by the bus and can be drained deterministically.
    pub async fn drain(&self) {
        let mut tasks = {
            let mut guard = self
                .async_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        while tasks.join_next().await.is_some() {}
    }

    /// Subscribes a typed [`EventHandler`] to an event type.
    pub fn subscribe<E, H>(&self, handler: H)
    where
        E: Event,
        H: EventHandler<E>,
    {
        let handler = Arc::new(handler);
        let erased: ErasedEventListener = Arc::new(move |any_arc: Arc<dyn Any + Send + Sync>| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                if let Some(event) = any_arc.downcast_ref::<E>() {
                    handler.handle(event).await
                } else {
                    Err(EventError::Bus(format!(
                        "failed to downcast event to '{}'",
                        E::TYPE
                    )))
                }
            })
        });

        if let Ok(mut subs) = self.subscribers.write() {
            subs.entry(TypeId::of::<E>()).or_default().push(erased);
        }
    }

    /// Subscribes an asynchronous closure or function to an event type.
    pub fn subscribe_fn<E, F, Fut>(&self, func: F)
    where
        E: Event,
        F: Fn(&E) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), EventError>> + Send + 'static,
    {
        struct FnHandler<F>(F);
        impl<E, F, Fut> EventHandler<E> for FnHandler<F>
        where
            E: Event,
            F: Fn(&E) -> Fut + Send + Sync + 'static,
            Fut: std::future::Future<Output = Result<(), EventError>> + Send + 'static,
        {
            fn handle(&self, event: &E) -> BoxFuture<'static, Result<(), EventError>> {
                Box::pin((self.0)(event))
            }
        }

        self.subscribe(FnHandler(func));
    }

    /// Returns the number of registered listeners for an event type.
    pub fn listener_count<E: Event>(&self) -> usize {
        if let Ok(subs) = self.subscribers.read() {
            subs.get(&TypeId::of::<E>()).map(|l| l.len()).unwrap_or(0)
        } else {
            0
        }
    }

    /// Dispatches an event synchronously, awaiting all registered listeners before returning.
    ///
    /// If any listener fails, returns [`EventError`].
    pub async fn publish_sync<E: Event>(&self, event: &E) -> Result<usize, EventError> {
        self.record(event);
        let listeners = {
            let subs = self
                .subscribers
                .read()
                .map_err(|e| EventError::Bus(e.to_string()))?;
            subs.get(&TypeId::of::<E>()).cloned().unwrap_or_default()
        };

        let count = listeners.len();
        let event_arc: Arc<dyn Any + Send + Sync> = Arc::new(event.clone());
        let current_tc = rume_observability::TraceContext::current();
        let span = tracing::info_span!(
            "event.publish_sync",
            event.type = E::TYPE,
            traceparent = current_tc
                .as_ref()
                .map(|tc| tc.traceparent.as_str())
                .unwrap_or(""),
        );

        let run_listeners = async move {
            for listener in listeners {
                // Why: wrap the synchronous closure invocation itself in
                // `catch_unwind` as well as polling the returned future, so a
                // listener that panics before returning its `BoxFuture` cannot
                // unwind `publish_sync` or abort remaining listeners.
                let fut = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                    listener(Arc::clone(&event_arc))
                })) {
                    Ok(fut) => fut,
                    Err(_) => {
                        return Err(EventError::ListenerError {
                            event_type: E::TYPE,
                            message: "event listener panicked".into(),
                        });
                    }
                };
                match AssertUnwindSafe(fut).catch_unwind().await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => return Err(err),
                    Err(_) => {
                        return Err(EventError::ListenerError {
                            event_type: E::TYPE,
                            message: "event listener panicked".into(),
                        });
                    }
                }
            }
            Ok(count)
        };

        if let Some(tc) = current_tc {
            // Why: pass `tc` directly into `scope_future(span, ...)` so `OpenTelemetryLayer`
            // creates a child `event.publish_sync` span under `tc` (passing `tc.new_child()` would
            // reference a nonexistent parent span ID), while without an OTel layer `with_context`
            // keeps `OtelContext::current()` populated for `TraceContext::current()` in listeners.
            tc.scope_future(span, run_listeners).await
        } else {
            run_listeners.instrument(span).await
        }
    }

    /// Dispatches an event asynchronously in a background task, returning immediately to the caller.
    ///
    /// Returns the number of listeners that will be notified.
    pub fn publish_async<E: Event>(&self, event: E) -> usize {
        self.record(&event);
        let listeners = {
            if let Ok(subs) = self.subscribers.read() {
                subs.get(&TypeId::of::<E>()).cloned().unwrap_or_default()
            } else {
                Vec::new()
            }
        };

        let count = listeners.len();
        if count > 0 {
            let event_arc: Arc<dyn Any + Send + Sync> = Arc::new(event);
            let current_tc = rume_observability::TraceContext::current();
            let span = tracing::info_span!(
                "event.publish_async",
                event.type = E::TYPE,
                traceparent = current_tc.as_ref().map(|tc| tc.traceparent.as_str()).unwrap_or(""),
            );
            let run_listeners = async move {
                for listener in listeners {
                    let fut = match std::panic::catch_unwind(AssertUnwindSafe(|| {
                        listener(Arc::clone(&event_arc))
                    })) {
                        Ok(fut) => fut,
                        Err(panic_payload) => {
                            tracing::error!(
                                "async event listener panicked synchronously: {panic_payload:?}"
                            );
                            continue;
                        }
                    };
                    match AssertUnwindSafe(fut).catch_unwind().await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            tracing::error!("async event listener returned error: {err}");
                        }
                        Err(panic_payload) => {
                            tracing::error!("async event listener panicked: {panic_payload:?}");
                        }
                    }
                }
            };
            let permits = Arc::clone(&self.async_permits);
            let delivery = async move {
                // Why: acquire inside the task so `publish_async` stays synchronous while
                // still bounding memory: excess deliveries wait instead of piling up
                // unbounded spawned futures.
                let _permit = permits
                    .acquire_owned()
                    .await
                    .expect("event bus semaphore is never closed");
                run_listeners.await;
            };
            let scoped = if let Some(tc) = current_tc {
                // Why: pass `tc` directly to `scope_future(span, ...)` so `OpenTelemetryLayer`
                // parents `event.publish_async` under `tc` across the task boundary
                // without inventing a phantom intermediate `span_id`, and non-OTel subscribers
                // still retain `OtelContext::current()` fallback inside spawned listeners.
                tc.scope_future(span, delivery).boxed()
            } else {
                delivery.instrument(span).boxed()
            };
            let mut tasks = self
                .async_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Reap finished deliveries so the JoinSet does not grow without bound.
            while tasks.try_join_next().is_some() {}
            tasks.spawn(scoped);
        }

        count
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) static SUBSCRIBER_TEST_LOCK: tokio::sync::Mutex<()> =
        tokio::sync::Mutex::const_new(());

    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
    struct TestSyncEvent {
        id: String,
    }

    impl Event for TestSyncEvent {
        const TYPE: &'static str = "test.sync_event";
    }

    #[tokio::test]
    async fn sync_panicking_listener_is_caught_in_publish_sync_and_publish_async() {
        let bus = EventBus::new();
        let second_done = Arc::new(tokio::sync::Notify::new());
        let second_done_clone = Arc::clone(&second_done);

        bus.subscribe_fn::<TestSyncEvent, _, _>(
            |_evt| -> std::future::Ready<Result<(), EventError>> {
                panic!("sync panic before returning future");
            },
        );
        bus.subscribe_fn::<TestSyncEvent, _, _>(move |_evt| {
            let notify = Arc::clone(&second_done_clone);
            async move {
                notify.notify_one();
                Ok(())
            }
        });

        let err = bus
            .publish_sync(&TestSyncEvent { id: "s1".into() })
            .await
            .unwrap_err();
        assert!(matches!(err, EventError::ListenerError { .. }));

        let notified = bus.publish_async(TestSyncEvent { id: "a1".into() });
        assert_eq!(notified, 2);
        tokio::time::timeout(std::time::Duration::from_secs(2), second_done.notified())
            .await
            .expect(
                "second healthy listener must still run in publish_async after first listener panics synchronously",
            );
    }
}
