#![no_main]

use libfuzzer_sys::fuzz_target;
use rume_foundation::util::strip_html_tags;

fuzz_target!(|data: &[u8]| {
    if let Ok(input) = std::str::from_utf8(data) {
        let _ = strip_html_tags(input);
    }
});
