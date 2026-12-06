#![no_main]

//! Invariants: sanitized filenames contain no path separators, NUL, control
//! characters, `..` segments, or trailing dot/space, and stay within 255 bytes.

use libfuzzer_sys::fuzz_target;
use rume_http::upload::{sanitize_filename, sniff_mime_type};

fuzz_target!(|data: &[u8]| {
    if let Ok(input) = std::str::from_utf8(data) {
        let out = sanitize_filename(input);
        assert!(!out.is_empty(), "sanitize_filename always returns a name");
        assert!(out.len() <= 255, "sanitized filename must be bounded");
        assert!(
            !out.contains(['/', '\\', '\0']),
            "path separators must be removed"
        );
        assert!(!out.contains(".."), "dot segments must be removed");
        assert!(
            !out.chars().any(|c| c.is_control()),
            "control characters must be removed"
        );
        assert!(
            !out.ends_with('.') && !out.ends_with(' '),
            "trailing dot/space must be trimmed"
        );
    }
    let _ = sniff_mime_type(data);
});
