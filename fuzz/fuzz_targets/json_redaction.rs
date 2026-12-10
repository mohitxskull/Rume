#![no_main]

//! Invariants: a sentinel secret under a secret key never survives redaction,
//! and every redacted JSON document is still valid JSON.

use libfuzzer_sys::fuzz_target;
use rume_observability::redaction::RedactionConfig;
use serde_json::Value;

const SENTINEL: &str = "RUME_FUZZ_SECRET_9f86d081";

fuzz_target!(|data: &[u8]| {
    let config = RedactionConfig::default();

    let mut injected = serde_json::json!({
        "password": SENTINEL,
        "nested": { "api_key": SENTINEL, "safe": "visible" },
    });
    if let Ok(Value::Object(extra)) = serde_json::from_slice::<Value>(data) {
        if let Some(map) = injected.as_object_mut() {
            map.extend(extra);
        }
    }
    config.redact_json_value(&mut injected);
    assert!(
        !injected.to_string().contains(SENTINEL),
        "sentinel secret leaked through redaction"
    );

    if let Some(output) = config.redact_json_bytes(data) {
        assert!(
            serde_json::from_str::<Value>(&output).is_ok(),
            "redacted output must stay valid JSON"
        );
    }
});
