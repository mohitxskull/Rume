//! Internal entry points exposed to the `fuzz/` targets.
//!
//! Behind the `fuzzing` feature only: the fuzz crate drives JWT parsing and
//! verification with fixed keys so malformed untrusted tokens cannot panic or
//! hang the parser.

use std::sync::{LazyLock, OnceLock};

use tokio::runtime::Runtime;

use crate::auth::jwt::{JwkSet, JwtAlgorithm, JwtValidationConfig, JwtVerifier};

fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("fuzz runtime")
    })
}

fn hmac_verifier(alg: JwtAlgorithm) -> JwtVerifier {
    JwtVerifier::from_hmac_secret(
        b"fuzz-only-hmac-secret-32-bytes!!!",
        JwtValidationConfig {
            allowed_algorithms: [alg].into_iter().collect(),
            ..Default::default()
        },
    )
    .expect("explicit HMAC config must be valid")
}

static HMAC_VERIFIERS: LazyLock<Vec<JwtVerifier>> = LazyLock::new(|| {
    vec![
        hmac_verifier(JwtAlgorithm::Hs256),
        hmac_verifier(JwtAlgorithm::Hs384),
        hmac_verifier(JwtAlgorithm::Hs512),
    ]
});

/// Parses and verifies an untrusted compact JWT against fixed HMAC secrets.
pub fn fuzz_jwt_verify(token: &str) {
    for verifier in HMAC_VERIFIERS.iter() {
        let _ = runtime().block_on(verifier.verify(token, 0));
    }
}

/// Returns `true` when any fixed HMAC verifier accepts `token`.
pub fn fuzz_jwt_accepts_hmac(token: &str) -> bool {
    HMAC_VERIFIERS
        .iter()
        .any(|verifier| runtime().block_on(verifier.verify(token, 0)).is_ok())
}

/// Decodes the JOSE header `alg` of a compact JWT, if it is well formed.
pub fn fuzz_jwt_header_alg(token: &str) -> Option<String> {
    use base64::Engine as _;
    let header = token.split('.').next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(header)
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("alg")?.as_str().map(str::to_owned)
}

/// Feeds arbitrary bytes through the static JWK-set key parser.
pub fn fuzz_jwk_set(data: &[u8]) {
    let Ok(set) = serde_json::from_slice::<JwkSet>(data) else {
        return;
    };
    let config = JwtValidationConfig {
        allowed_algorithms: [
            JwtAlgorithm::Rs256,
            JwtAlgorithm::Es256,
            JwtAlgorithm::Hs256,
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let _ = JwtVerifier::from_jwk_set(set, config);
}
