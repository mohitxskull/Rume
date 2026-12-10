#![no_main]

//! Invariants: random tokens never verify against a fixed signing key, a valid
//! token verifies exactly for its purpose, and TOTP base32 decoding is total.

use libfuzzer_sys::fuzz_target;
use rume_security::auth::mfa::{TotpConfig, TotpSecret};
use rume_security::auth::{SignedTokenClaims, TokenSigner};

fuzz_target!(|data: &[u8]| {
    let signer = TokenSigner::new(b"fuzz-fixed-token-signer-secret-32b!").expect("signer");
    let Ok(token) = std::str::from_utf8(data) else {
        return;
    };

    // A random token must never verify against the fixed key.
    assert!(
        signer.verify(token, "fuzz", 0).is_err(),
        "arbitrary token verified against a fixed key"
    );

    // A token signed for one purpose must not verify for another.
    let claims = SignedTokenClaims {
        purpose: "fuzz".to_string(),
        subject: "subject".to_string(),
        expires_at: u64::MAX,
        issued_at: 0,
        nonce: "nonce".to_string(),
        metadata: Default::default(),
    };
    let signed = signer.sign(&claims).expect("sign");
    assert!(signer.verify(&signed, "fuzz", 0).is_ok());
    assert!(signer.verify(&signed, "other", 0).is_err());

    let _ = TotpSecret::from_base32(token, TotpConfig::default());
});
