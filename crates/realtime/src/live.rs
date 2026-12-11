//! Bridge from live views to [`RealtimeHub`] room subscriptions.
//!
//! The generic live view primitives ([`LiveFragment`](rume_views::LiveFragment),
//! [`LiveRegistry`], [`LiveSource`]) live in `rume-views` and have no transport
//! dependency. This adapter is the only piece that knows about realtime, so it
//! lives here.

use std::fmt;

use rume_views::{LiveEvent, LiveRecvFuture, LiveRegistry, LiveSource};

use crate::realtime::hub::RealtimeSubscription;
use crate::realtime::{RealtimeError, RealtimeEvent, RealtimeHub, RealtimeRecv};

/// A [`LiveSource`] backed by [`RealtimeHub`] room subscriptions.
///
/// Events are mapped to targets by their JSON `target` field:
/// `RealtimeEvent::new("orders.changed", json!({"target": "orders"}))`.
/// Events without a string `target` are ignored. The event payload is never
/// rendered into a patch.
pub struct RealtimeLiveSource {
    subscriptions: Vec<RealtimeSubscription>,
}

impl RealtimeLiveSource {
    /// Subscribes to every room used by `registry` for `tenant`.
    pub async fn for_registry(
        hub: &RealtimeHub,
        tenant: &str,
        registry: &LiveRegistry,
    ) -> Result<Self, RealtimeError> {
        let rooms = registry.rooms();
        let mut subscriptions = Vec::with_capacity(rooms.len());
        for room in rooms {
            subscriptions.push(hub.subscribe(tenant, room).await?);
        }
        Ok(Self { subscriptions })
    }
}

impl fmt::Debug for RealtimeLiveSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RealtimeLiveSource")
            .field("subscriptions", &self.subscriptions.len())
            .finish()
    }
}

impl LiveSource for RealtimeLiveSource {
    fn recv(&mut self) -> LiveRecvFuture<'_> {
        Box::pin(async move {
            loop {
                if self.subscriptions.is_empty() {
                    return None;
                }
                let futures: Vec<_> = self
                    .subscriptions
                    .iter_mut()
                    .map(|subscription| Box::pin(subscription.recv()))
                    .collect();
                let (received, index, remaining) = futures_util::future::select_all(futures).await;
                drop(remaining);
                match received {
                    RealtimeRecv::Event(event) => {
                        if let Some(target) = event_target(&event) {
                            return Some(LiveEvent::new(target));
                        }
                    }
                    RealtimeRecv::Lagged(skipped) => {
                        tracing::warn!(skipped, "realtime live source lagged");
                    }
                    RealtimeRecv::Shutdown | RealtimeRecv::Closed => {
                        self.subscriptions.remove(index);
                    }
                }
            }
        })
    }
}

fn event_target(event: &RealtimeEvent) -> Option<&str> {
    event.data.get("target").and_then(serde_json::Value::as_str)
}

#[cfg(test)]
mod tests {
    use rume_views::{Html, LiveFragment, LiveRegistry};

    use super::*;
    use crate::realtime::{RealtimeConfig, RealtimeEvent, RealtimeHub};

    #[tokio::test]
    async fn realtime_source_maps_target_field_and_ignores_other_events() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let mut registry = LiveRegistry::new();
        registry
            .try_register(LiveFragment::new("orders", "orders", || async {
                Html::empty()
            }))
            .expect("register");

        let mut source = RealtimeLiveSource::for_registry(&hub, "tenant-a", &registry)
            .await
            .expect("subscribe");

        hub.publish(
            "tenant-a",
            "orders",
            RealtimeEvent::new("noise", serde_json::json!({"ignored": true})),
        )
        .await
        .expect("publish noise");

        hub.publish(
            "tenant-a",
            "orders",
            RealtimeEvent::new("orders.changed", serde_json::json!({"target": "orders"})),
        )
        .await
        .expect("publish target");

        assert_eq!(source.recv().await, Some(LiveEvent::new("orders")));
    }
}
