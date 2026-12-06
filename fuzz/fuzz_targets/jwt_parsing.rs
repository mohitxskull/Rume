#![no_main]

//! Invariants: `alg: none` never verifies, arbitrary tokens never verify
//! against the fixed HMAC keys, and the JWK-set parser never panics.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(token) = std::str::from_utf8(data) else {
        return;
    };
    let accepted = rume_security::fuzz_support::fuzz_jwt_accepts_hmac(token);
    if let Some(alg) = rume_security::fuzz_support::fuzz_jwt_header_alg(token) {
        assert!(
            !(alg.eq_ignore_ascii_case("none") && accepted),
            "alg:none must never verify"
        );
    }
    rume_security::fuzz_support::fuzz_jwt_verify(token);
    rume_security::fuzz_support::fuzz_jwk_set(data);
});
