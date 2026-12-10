#![no_main]

//! Invariants: loopback, link-local, private, and IPv4-mapped loopback hosts
//! are always rejected by the SSRF host validator.

use libfuzzer_sys::fuzz_target;
use rume_foundation::ssrf::validate_host;

fuzz_target!(|data: &[u8]| {
    let Ok(host) = std::str::from_utf8(data) else {
        return;
    };
    for forbidden in [
        "127.0.0.1",
        "169.254.169.254",
        "10.0.0.1",
        "::1",
        "[::1]",
        "::ffff:127.0.0.1",
        "localhost",
        "evil.localhost",
        "metadata.google.internal",
        "0x7f000001",
        "2130706433",
    ] {
        assert!(
            validate_host(forbidden).is_err(),
            "{forbidden} must be rejected"
        );
    }
    let _ = validate_host(host);
});
