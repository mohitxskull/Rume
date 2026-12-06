#![no_main]

//! Invariants: `no-store` always disables both read and write caching, and an
//! empty or corrupted `v1=` webhook signature is never accepted.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    let mut lines = input.split('\n');
    let cache_control = lines.next().unwrap_or_default();
    let signature = lines.next().unwrap_or_default();
    let headers: String = lines.take(16).collect::<Vec<_>>().join("\n");

    let (skip_read, skip_write) =
        rume_http::fuzz_support::fuzz_parse_request_cache_control(Some(cache_control));
    if cache_control.to_ascii_lowercase().contains("no-store") {
        assert!(
            skip_read && skip_write,
            "no-store must skip both read and write"
        );
    }

    rume_http::fuzz_support::fuzz_cache_response_policy(&headers);
    rume_http::fuzz_support::fuzz_etag_matching(data, cache_control, true);

    let accepted = rume_http::fuzz_support::fuzz_parse_webhook_signature(signature);
    if accepted {
        let lower = signature.to_ascii_lowercase();
        let v1 = lower
            .split(',')
            .find_map(|part| part.trim().strip_prefix("v1="))
            .unwrap_or_default();
        assert!(
            v1.len() == 64 && v1.chars().all(|c| c.is_ascii_hexdigit()),
            "accepted v1 signature must be 32 hex-encoded bytes"
        );
    }
});
