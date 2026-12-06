#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(token) = std::str::from_utf8(data) {
        rume_security::fuzz_support::fuzz_jwt_verify(token);
    }
});
