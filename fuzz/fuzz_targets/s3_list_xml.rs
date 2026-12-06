#![no_main]

//! Invariant: the S3 `ListObjectsV2` parser never panics and returns a bounded
//! number of keys.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(xml) = std::str::from_utf8(data) else {
        return;
    };
    let _ = rume_data::storage::s3::fuzz_support::fuzz_parse_list_objects_v2(xml);
});
