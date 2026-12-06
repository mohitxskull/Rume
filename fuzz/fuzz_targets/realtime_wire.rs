#![no_main]

//! Invariants: channel names with control characters, overlong names, or bad
//! separators are rejected, and the event envelope decoder never panics.

use libfuzzer_sys::fuzz_target;
use rume_realtime::broadcast::{Channel, MAX_CHANNEL_WIRE_NAME_LEN};
use rume_realtime::realtime::hub::RealtimeEvent;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    if let Ok(channel) = Channel::parse_wire_name(input) {
        assert!(!input.is_empty());
        assert!(channel.wire_name().len() <= MAX_CHANNEL_WIRE_NAME_LEN);
        assert!(!channel.wire_name().chars().any(char::is_control));
    }

    let overlong = "a".repeat(MAX_CHANNEL_WIRE_NAME_LEN + 1);
    assert!(Channel::parse_wire_name(&overlong).is_err());
    assert!(Channel::parse_wire_name("bad\0name").is_err());

    if let Ok(event) = serde_json::from_slice::<RealtimeEvent>(data) {
        let _ = event.is_excluded_for("socket");
    }
});
