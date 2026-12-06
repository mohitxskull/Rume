#![no_main]

//! Invariants: sanitized multipart filenames are path-free and control-free,
//! and MIME sniffing never panics on arbitrary bytes.

use libfuzzer_sys::fuzz_target;
use rume_http::upload::{sanitize_filename, sniff_mime_type};

fuzz_target!(|data: &[u8]| {
    if let Ok(input) = std::str::from_utf8(data) {
        let name = sanitize_filename(input);
        assert!(!name.contains('/') && !name.contains('\\') && !name.contains('\0'));
        assert!(!name.chars().any(char::is_control));
        assert!(!name.starts_with('.'));
    }
    if let Some(mime) = sniff_mime_type(data) {
        assert!(mime.contains('/'), "sniffed MIME type must be well formed");
    }
});
