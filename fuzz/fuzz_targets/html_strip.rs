#![no_main]

//! Invariants: stripping is idempotent and the output never contains a
//! tag-like `<` sequence or a raw `<script`.

use libfuzzer_sys::fuzz_target;
use rume_foundation::util::strip_html_tags;

fn has_tag_like(input: &str) -> bool {
    let bytes = input.as_bytes();
    (0..bytes.len()).any(|i| {
        bytes[i] == b'<'
            && bytes
                .get(i + 1)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/' || *b == b'!')
    })
}

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    let once = strip_html_tags(input).into_owned();
    let twice = strip_html_tags(&once).into_owned();
    assert_eq!(once, twice, "strip must be idempotent");
    assert!(
        !has_tag_like(&once),
        "stripped output still contains tag syntax: {once:?}"
    );
    assert!(
        !once.to_ascii_lowercase().contains("<script"),
        "stripped output contains a script tag"
    );
});
