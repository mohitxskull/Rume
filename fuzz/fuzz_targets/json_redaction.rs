#![no_main]

use libfuzzer_sys::fuzz_target;
use rume_observability::redaction::RedactionConfig;

fuzz_target!(|data: &[u8]| {
    let _ = RedactionConfig::default().redact_json_bytes(data);
});
