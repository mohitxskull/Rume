#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    let mut lines = input.split('\n');
    let first = lines.next().unwrap_or_default();
    let headers: String = lines.take(16).collect::<Vec<_>>().join("\n");

    rume_http::fuzz_support::fuzz_parse_request_cache_control(Some(first));
    rume_http::fuzz_support::fuzz_cache_response_policy(&headers);
    rume_http::fuzz_support::fuzz_etag_matching(data, first, true);
    rume_http::fuzz_support::fuzz_parse_webhook_signature(first);
});
