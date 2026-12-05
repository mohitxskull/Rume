#![no_main]

use libfuzzer_sys::fuzz_target;
use rume_http::upload::{sanitize_filename, sniff_mime_type};

fuzz_target!(|data: &[u8]| {
    if let Ok(input) = std::str::from_utf8(data) {
        let _ = sanitize_filename(input);
    }
    let _ = sniff_mime_type(data);
});
