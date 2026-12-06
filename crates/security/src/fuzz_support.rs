//! Internal entry points exposed to the `fuzz/` targets.
//!
//! Behind the `fuzzing` feature only: the fuzz crate drives JWT parsing and
//! verification with a fixed HMAC key so malformed untrusted tokens cannot
//! panic or hang the parser.

use std::sync::OnceLock;

use tokio::runtime::Runtime;

use crate::auth::jwt::{JwtAlgorithm, JwtValidationConfig, JwtVerifier};

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fuzz runtime")
    })
}

/// Parses and verifies an untrusted compact JWT against a fixed HMAC secret.
pub fn fuzz_jwt_verify(token: &str) {
    let config = JwtValidationConfig {
        allowed_algorithms: [JwtAlgorithm::Hs256].into_iter().collect(),
        ..Default::default()
    };
    let verifier = JwtVerifier::from_hmac_secret(b"fuzz-only-hmac-secret-32-bytes!!!", config)
        .expect("explicit HMAC config must be valid");
    let _ = runtime().block_on(verifier.verify(token, 0));
}
