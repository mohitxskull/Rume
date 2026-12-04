use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::outbox::error::OutboxError;
use crate::outbox::message::OutboxMessage;
use crate::outbox::repository::BoxFuture;

/// Type alias for a cancellable message dispatch callback that observes a lost-lease cancellation flag.
pub type CancellableMessageDispatcher = Arc<
    dyn Fn(&OutboxMessage, Arc<AtomicBool>) -> BoxFuture<'static, Result<(), OutboxError>>
        + Send
        + Sync
        + 'static,
>;

/// Builds a dispatcher closure that publishes [`OutboxMessage`]s to any
/// [`BrokerPublisher`](crate::broker::BrokerPublisher) with `message_id`, `event_type`, and
/// W3C `traceparent`/`tracestate` headers.
pub fn broker_dispatcher(
    broker: Arc<dyn crate::broker::BrokerPublisher>,
) -> impl Fn(&OutboxMessage) -> BoxFuture<'static, Result<(), OutboxError>> + Send + Sync + 'static
{
    move |msg: &OutboxMessage| {
        let broker = Arc::clone(&broker);
        let msg_id = msg.id.clone();
        let event_type = msg.event_type.clone();
        let payload = msg.payload.clone();
        let msg_trace_context = msg.trace_context.clone();
        Box::pin(async move {
            let mut headers = BTreeMap::new();
            headers.insert("message_id".to_string(), msg_id);
            headers.insert("event_type".to_string(), event_type.clone());
            // Why: capture `TraceContext::current()` inside the async future so it
            // observes the child span entered by `tc.scope_future(span, fut)` in
            // `OutboxRelay::poll_and_dispatch` instead of synchronously capturing
            // any ambient span active before entering the scope.
            let trace_ctx = rume_observability::TraceContext::current().or_else(|| {
                msg_trace_context
                    .as_deref()
                    .and_then(rume_observability::TraceContext::parse_serialized)
            });
            if let Some(tc) = trace_ctx {
                headers.insert("traceparent".to_string(), tc.traceparent);
                if let Some(ts) = tc.tracestate {
                    headers.insert("tracestate".to_string(), ts);
                }
            }
            let broker_msg = crate::broker::BrokerMessage {
                topic: event_type,
                payload,
                headers,
            };
            broker
                .publish(broker_msg)
                .await
                .map_err(|e| OutboxError::Dispatch(e.to_string()))
        })
    }
}
