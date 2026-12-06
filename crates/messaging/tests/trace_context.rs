//! Trace-context propagation for synchronous event publishes.
//!
//! Runs in its own test binary: `tracing-core` caches callsite interest
//! globally, so other tests in the library binary can disable these spans.

use std::sync::{Arc, Mutex};

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::SdkTracerProvider;
use rume_messaging::events::{Event, EventBus};
use serde::{Deserialize, Serialize};
use tracing_subscriber::layer::SubscriberExt as _;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TestSyncEvent {
    id: String,
}

impl Event for TestSyncEvent {
    const TYPE: &'static str = "test.sync_event";
}

#[tokio::test]
async fn event_bus_publish_sync_creates_span_and_propagates_trace_context() {
    // Why: `tracing-core` caches per-callsite `Interest` globally across threads.
    // Concurrent tests without an active subscriber can cache `Interest::never()` on
    // `event.publish_sync` or `test.caller`, so serialize subscriber-override tests
    // and rebuild the interest cache after installing each test subscriber.

    let parent_trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let parent_span_id = "00f067aa0ba902b7";
    let parent_tc = rume_observability::TraceContext::from_traceparent(format!(
        "00-{parent_trace_id}-{parent_span_id}-01"
    ));

    // 1. With OpenTelemetryLayer active: listener observes preserved trace_id and child span_id
    let provider = SdkTracerProvider::builder().build();
    let tracer = provider.tracer("event-bus-test");
    let subscriber =
        tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();

    let bus = EventBus::new();
    let seen_otel = Arc::new(Mutex::new(None::<rume_observability::TraceContext>));
    let seen_otel_clone = Arc::clone(&seen_otel);
    bus.subscribe_fn::<TestSyncEvent, _, _>(move |_evt| {
        let seen = Arc::clone(&seen_otel_clone);
        async move {
            *seen.lock().unwrap() = rume_observability::TraceContext::current();
            Ok(())
        }
    });

    let caller_tc = Arc::new(Mutex::new(None::<rume_observability::TraceContext>));
    let caller_tc_clone = Arc::clone(&caller_tc);
    let root_span = tracing::info_span!("test.caller");
    parent_tc
        .scope_future(root_span, async move {
            *caller_tc_clone.lock().unwrap() = rume_observability::TraceContext::current();
            bus.publish_sync(&TestSyncEvent { id: "evt-1".into() })
                .await
                .unwrap();
        })
        .await;

    let caller_tc = caller_tc
        .lock()
        .unwrap()
        .clone()
        .expect("caller must observe TraceContext::current()");
    let listener_tc = seen_otel
        .lock()
        .unwrap()
        .clone()
        .expect("listener must observe TraceContext::current()");
    assert_eq!(listener_tc.trace_id(), parent_trace_id);
    assert_ne!(
        listener_tc.span_id(),
        caller_tc.span_id(),
        "event.publish_sync span must allocate a child span_id under OpenTelemetryLayer"
    );

    // 2. Without OpenTelemetryLayer: fallback preserves TraceContext::current() trace_id
    drop(_guard);
    let no_otel_sub = tracing_subscriber::registry();
    let _no_otel_guard = tracing::subscriber::set_default(no_otel_sub);
    tracing::callsite::rebuild_interest_cache();
    let bus_no_otel = EventBus::new();
    let seen_no_otel = Arc::new(Mutex::new(None::<rume_observability::TraceContext>));
    let seen_no_otel_clone = Arc::clone(&seen_no_otel);
    bus_no_otel.subscribe_fn::<TestSyncEvent, _, _>(move |_evt| {
        let seen = Arc::clone(&seen_no_otel_clone);
        async move {
            *seen.lock().unwrap() = rume_observability::TraceContext::current();
            Ok(())
        }
    });

    let fallback_span = tracing::info_span!("test.caller_no_otel");
    parent_tc
        .scope_future(fallback_span, async move {
            bus_no_otel
                .publish_sync(&TestSyncEvent { id: "evt-2".into() })
                .await
                .unwrap();
        })
        .await;
    let fallback_tc = seen_no_otel
        .lock()
        .unwrap()
        .clone()
        .expect("listener must observe TraceContext::current() without OTel layer");
    assert_eq!(fallback_tc.trace_id(), parent_trace_id);
}
