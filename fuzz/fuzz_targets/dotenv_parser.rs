#![no_main]

//! Invariant: the `.env` parser never panics and, on success, produces only
//! non-empty keys without whitespace.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(content) = std::str::from_utf8(data) else {
        return;
    };
    let _ = rume_foundation::env::loading::fuzz_parse_dotenv(content);
});
