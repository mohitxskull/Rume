//! The [`Broadcast`] trait bridging typed application events to real-time channels.

use rume_messaging::events::Event;
use serde::Serialize;

use crate::broadcast::channel::Channel;
use crate::broadcast::error::BroadcastError;

/// An application event that can be delivered to real-time channels.
///
/// `Broadcast` extends [`Event`], so an event keeps a single canonical
/// [`Event::TYPE`] used by the event bus and by the real-time wire name.
///
/// ```
/// use rume_messaging::events::Event;
/// use rume_realtime::broadcast::{Broadcast, BroadcastError, Channel};
///
/// #[derive(Debug, Clone, serde::Serialize)]
/// struct OrderShipped {
///     order_id: i64,
///     internal_note: String,
/// }
///
/// impl Event for OrderShipped {
///     const TYPE: &'static str = "order.shipped";
/// }
///
/// impl Broadcast for OrderShipped {
///     fn channels(&self) -> Vec<Channel> {
///         vec![Channel::private(format!("orders.{}", self.order_id))]
///     }
///
///     fn payload(&self) -> Result<serde_json::Value, BroadcastError> {
///         // Explicit projection: `internal_note` is never sent to clients.
///         Ok(serde_json::json!({ "order_id": self.order_id }))
///     }
/// }
/// ```
pub trait Broadcast: Event {
    /// Channels this event is delivered to.
    fn channels(&self) -> Vec<Channel>;

    /// JSON payload delivered to subscribers.
    ///
    /// The default serializes the event with [`serde_json`] when it implements
    /// [`serde::Serialize`]. Override it to send an explicit projection; fields
    /// not returned here are never sent to clients.
    fn payload(&self) -> Result<serde_json::Value, BroadcastError>
    where
        Self: Serialize + Sized,
    {
        serde_json::to_value(self).map_err(|err| {
            tracing::error!(
                error = %err,
                event = Self::TYPE,
                "failed to serialize broadcast payload"
            );
            BroadcastError::Payload
        })
    }

    /// Wire event name. Defaults to [`Event::TYPE`].
    fn event_name(&self) -> &'static str {
        Self::TYPE
    }

    /// Whether this event should be broadcast at all.
    ///
    /// Returning `false` skips payload serialization and delivery entirely.
    fn broadcast_when(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[derive(Debug, Clone, Serialize)]
    struct Ping {
        n: i64,
    }

    impl Event for Ping {
        const TYPE: &'static str = "ping";
    }

    impl Broadcast for Ping {
        fn channels(&self) -> Vec<Channel> {
            vec![Channel::public("lobby")]
        }
    }

    #[test]
    fn defaults_serialize_payload_and_reuse_event_type() {
        let ping = Ping { n: 7 };
        assert_eq!(ping.payload().expect("payload"), json!({ "n": 7 }));
        assert_eq!(ping.event_name(), "ping");
        assert!(ping.broadcast_when());
        assert_eq!(ping.channels(), vec![Channel::public("lobby")]);
    }
}
