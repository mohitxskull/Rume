#![no_main]

//! Invariant: every successfully parsed trace context round-trips through the
//! serialized wire form.

use libfuzzer_sys::fuzz_target;
use rume_observability::trace_context::TraceContext;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    if let Some(tc) = TraceContext::parse_serialized(input) {
        let serialized = tc.to_serialized();
        assert_eq!(
            TraceContext::parse_serialized(&serialized),
            Some(tc),
            "trace context must round-trip"
        );
    }
    let tc = TraceContext::from_traceparent(input);
    let _ = tc.to_otel_context();
});
