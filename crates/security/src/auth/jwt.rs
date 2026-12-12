//! Pure-Rust JWT and JWKS verification.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
#[cfg(feature = "jwt-ecdsa")]
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
#[cfg(feature = "jwt-ecdsa")]
use p384::ecdsa::{Signature as P384Signature, VerifyingKey as P384VerifyingKey};
#[cfg(feature = "jwt-rsa")]
use rsa::pkcs1v15::{Signature as RsaSignature, VerifyingKey as RsaVerifyingKey};
#[cfg(feature = "jwt-rsa")]
use rsa::{BoxedUint, PublicKey as RsaPublicKey};
use rume_foundation::time::{Clock, MonotonicInstant, SystemClock};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Sha256, Sha384, Sha512};
#[cfg(any(feature = "jwt-ecdsa", feature = "jwt-rsa"))]
use signature::Verifier as _;
use subtle::ConstantTimeEq;
use tokio::sync::RwLock;
use zeroize::Zeroizing;

use crate::auth::error::AuthError;
use crate::auth::identity::AuthUser;
use crate::auth::session::BoxFuture;

/// Minimum RSA modulus size accepted from a JWK (2048 bits).
#[cfg(feature = "jwt-rsa")]
const MIN_RSA_MODULUS_BYTES: usize = 256;
/// Maximum RSA modulus size accepted from a JWK (8192 bits).
#[cfg(feature = "jwt-rsa")]
const MAX_RSA_MODULUS_BYTES: usize = 1024;
/// Maximum JWKS HTTP response size (1 MiB).
#[cfg(feature = "http-client")]
const MAX_JWKS_RESPONSE_BYTES: usize = 1024 * 1024;
#[cfg(feature = "http-client")]
const DEFAULT_JWKS_TIMEOUT: Duration = Duration::from_secs(10);

/// Supported JWT signing algorithms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum JwtAlgorithm {
    /// HMAC-SHA256.
    Hs256,
    /// HMAC-SHA384.
    Hs384,
    /// HMAC-SHA512.
    Hs512,
    /// RSASSA-PKCS1-v1_5 using SHA-256.
    Rs256,
    /// RSASSA-PKCS1-v1_5 using SHA-384.
    Rs384,
    /// RSASSA-PKCS1-v1_5 using SHA-512.
    Rs512,
    /// ECDSA using P-256 and SHA-256.
    Es256,
    /// ECDSA using P-384 and SHA-384.
    Es384,
}

impl JwtAlgorithm {
    fn from_jwt_alg(alg: &str) -> Option<Self> {
        match alg {
            "HS256" => Some(Self::Hs256),
            "HS384" => Some(Self::Hs384),
            "HS512" => Some(Self::Hs512),
            "RS256" => Some(Self::Rs256),
            "RS384" => Some(Self::Rs384),
            "RS512" => Some(Self::Rs512),
            "ES256" => Some(Self::Es256),
            "ES384" => Some(Self::Es384),
            _ => None,
        }
    }

    fn as_jwt_alg(self) -> &'static str {
        match self {
            Self::Hs256 => "HS256",
            Self::Hs384 => "HS384",
            Self::Hs512 => "HS512",
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
        }
    }

    fn is_hmac(self) -> bool {
        matches!(self, Self::Hs256 | Self::Hs384 | Self::Hs512)
    }
}

/// JSON Web Key (RFC 7517).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jwk {
    /// Key type (`"RSA"`, `"EC"`, `"oct"`).
    pub kty: String,
    /// Key ID.
    pub kid: Option<String>,
    /// Public key use (`"sig"`, `"enc"`).
    #[serde(rename = "use")]
    pub key_use: Option<String>,
    /// Key operations.
    pub key_ops: Option<Vec<String>>,
    /// Algorithm.
    pub alg: Option<String>,
    /// RSA modulus (base64url).
    pub n: Option<String>,
    /// RSA exponent (base64url).
    pub e: Option<String>,
    /// EC curve (`"P-256"`, `"P-384"`).
    pub crv: Option<String>,
    /// EC x coordinate (base64url).
    pub x: Option<String>,
    /// EC y coordinate (base64url).
    pub y: Option<String>,
    /// Symmetric key material (base64url).
    pub k: Option<String>,
}

impl std::fmt::Debug for Jwk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jwk")
            .field("kty", &self.kty)
            .field("kid", &self.kid)
            .field("key_use", &self.key_use)
            .field("key_ops", &self.key_ops)
            .field("alg", &self.alg)
            .field("n", &self.n)
            .field("e", &self.e)
            .field("crv", &self.crv)
            .field("x", &self.x)
            .field("y", &self.y)
            .field("k", &self.k.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// JSON Web Key Set (RFC 7517).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JwkSet {
    /// Keys in the set.
    pub keys: Vec<Jwk>,
}

/// Validation policy for [`JwtVerifier`].
#[derive(Debug, Clone)]
pub struct JwtValidationConfig {
    /// Explicitly allow-listed JWT algorithms (must be non-empty).
    pub allowed_algorithms: BTreeSet<JwtAlgorithm>,
    /// Accepted `iss` values (empty disables issuer check).
    pub expected_issuers: Vec<String>,
    /// Accepted `aud` values (empty disables audience check).
    pub expected_audiences: Vec<String>,
    /// Clock skew leeway in seconds (default: `30`).
    pub leeway_secs: u64,
    /// Require `exp` claim (default: `true`).
    pub require_exp: bool,
    /// Require `sub` claim (default: `true`).
    pub require_sub: bool,
}

impl Default for JwtValidationConfig {
    fn default() -> Self {
        Self {
            allowed_algorithms: BTreeSet::new(),
            expected_issuers: Vec::new(),
            expected_audiences: Vec::new(),
            leeway_secs: 30,
            require_exp: true,
            require_sub: true,
        }
    }
}

/// Verified JWT claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwtClaims {
    /// Subject (`sub`).
    pub sub: Option<String>,
    /// Issuer (`iss`).
    pub iss: Option<String>,
    /// Audience (`aud`), normalized to a list.
    pub aud: Vec<String>,
    /// Expiration time (`exp`).
    pub exp: Option<u64>,
    /// Not before (`nbf`).
    pub nbf: Option<u64>,
    /// Issued at (`iat`).
    pub iat: Option<u64>,
    /// JWT ID (`jti`).
    pub jti: Option<String>,
    /// Additional custom claims.
    pub extra: Map<String, Value>,
}

impl JwtClaims {
    /// Maps verified JWT claims into an [`AuthUser`].
    pub fn into_auth_user(self) -> Result<AuthUser, AuthError> {
        let sub = self
            .sub
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AuthError::InvalidCredentials("missing sub claim".to_owned()))?;

        let mut user = AuthUser::new(sub);

        if let Some(tenant_id) = self.extra.get("tenant_id").and_then(Value::as_str)
            && !tenant_id.is_empty()
        {
            user = user.with_tenant_id(tenant_id);
        }

        if let Some(roles) = self.extra.get("roles") {
            match roles {
                Value::Array(arr) => {
                    user = user.with_roles(arr.iter().filter_map(Value::as_str));
                }
                Value::String(role) if !role.is_empty() => {
                    user = user.with_role(role);
                }
                _ => {}
            }
        }

        if let Some(Value::Array(perms)) = self.extra.get("permissions") {
            user = user.with_permissions(perms.iter().filter_map(Value::as_str));
        }

        if let Some(scope) = self.extra.get("scope").and_then(Value::as_str) {
            user = user.with_permissions(scope.split_whitespace().filter(|s| !s.is_empty()));
        }

        Ok(user)
    }
}

/// Async trait for fetching a [`JwkSet`] from a remote or test source.
pub trait JwksFetcher: Send + Sync + 'static {
    /// Fetches the current [`JwkSet`].
    fn fetch_jwks(&self) -> BoxFuture<'_, Result<JwkSet, AuthError>>;
}

#[derive(Clone)]
enum KeyMaterial {
    Hmac(Zeroizing<Vec<u8>>),
    #[cfg(feature = "jwt-rsa")]
    Rsa(RsaPublicKey),
    #[cfg(feature = "jwt-ecdsa")]
    EcP256(P256VerifyingKey),
    #[cfg(feature = "jwt-ecdsa")]
    EcP384(P384VerifyingKey),
}

#[derive(Clone)]
struct ParsedKey {
    kid: Option<String>,
    alg: Option<JwtAlgorithm>,
    material: KeyMaterial,
}

impl ParsedKey {
    fn is_compatible_with(&self, alg: JwtAlgorithm) -> bool {
        if let Some(key_alg) = self.alg
            && key_alg != alg
        {
            return false;
        }
        match (&self.material, alg) {
            (
                KeyMaterial::Hmac(_),
                JwtAlgorithm::Hs256 | JwtAlgorithm::Hs384 | JwtAlgorithm::Hs512,
            ) => true,
            #[cfg(feature = "jwt-rsa")]
            (
                KeyMaterial::Rsa(_),
                JwtAlgorithm::Rs256 | JwtAlgorithm::Rs384 | JwtAlgorithm::Rs512,
            ) => true,
            #[cfg(feature = "jwt-ecdsa")]
            (KeyMaterial::EcP256(_), JwtAlgorithm::Es256)
            | (KeyMaterial::EcP384(_), JwtAlgorithm::Es384) => true,
            _ => false,
        }
    }

    fn verify(&self, alg: JwtAlgorithm, signing_input: &[u8], signature: &[u8]) -> bool {
        if !self.is_compatible_with(alg) {
            return false;
        }
        match (&self.material, alg) {
            (KeyMaterial::Hmac(secret), JwtAlgorithm::Hs256) => {
                verify_hmac::<Hmac<Sha256>>(secret, signing_input, signature)
            }
            (KeyMaterial::Hmac(secret), JwtAlgorithm::Hs384) => {
                verify_hmac::<Hmac<Sha384>>(secret, signing_input, signature)
            }
            (KeyMaterial::Hmac(secret), JwtAlgorithm::Hs512) => {
                verify_hmac::<Hmac<Sha512>>(secret, signing_input, signature)
            }
            #[cfg(feature = "jwt-rsa")]
            (KeyMaterial::Rsa(pk), JwtAlgorithm::Rs256) => {
                let Ok(sig) = RsaSignature::try_from(signature) else {
                    return false;
                };
                RsaVerifyingKey::<Sha256>::new(pk.clone())
                    .verify(signing_input, &sig)
                    .is_ok()
            }
            #[cfg(feature = "jwt-rsa")]
            (KeyMaterial::Rsa(pk), JwtAlgorithm::Rs384) => {
                let Ok(sig) = RsaSignature::try_from(signature) else {
                    return false;
                };
                RsaVerifyingKey::<Sha384>::new(pk.clone())
                    .verify(signing_input, &sig)
                    .is_ok()
            }
            #[cfg(feature = "jwt-rsa")]
            (KeyMaterial::Rsa(pk), JwtAlgorithm::Rs512) => {
                let Ok(sig) = RsaSignature::try_from(signature) else {
                    return false;
                };
                RsaVerifyingKey::<Sha512>::new(pk.clone())
                    .verify(signing_input, &sig)
                    .is_ok()
            }
            #[cfg(feature = "jwt-ecdsa")]
            (KeyMaterial::EcP256(vk), JwtAlgorithm::Es256) => {
                let Ok(sig) = P256Signature::from_slice(signature) else {
                    return false;
                };
                vk.verify(signing_input, &sig).is_ok()
            }
            #[cfg(feature = "jwt-ecdsa")]
            (KeyMaterial::EcP384(vk), JwtAlgorithm::Es384) => {
                let Ok(sig) = P384Signature::from_slice(signature) else {
                    return false;
                };
                vk.verify(signing_input, &sig).is_ok()
            }
            _ => false,
        }
    }
}

fn verify_hmac<M: KeyInit + Mac>(secret: &[u8], signing_input: &[u8], signature: &[u8]) -> bool {
    let Ok(mut mac) = M::new_from_slice(secret) else {
        return false;
    };
    mac.update(signing_input);
    let expected = mac.finalize().into_bytes();
    bool::from(expected.as_slice().ct_eq(signature))
}

fn parse_single_jwk(jwk: &Jwk) -> Result<Option<ParsedKey>, String> {
    // RFC 7517 §4.2: skip non-signing keys (e.g. "enc") while treating `use == None` as eligible.
    if let Some(key_use) = jwk.key_use.as_deref()
        && key_use != "sig"
    {
        return Ok(None);
    }
    // RFC 7517 §4.3: skip keys whose `key_ops` explicitly excludes `"verify"`.
    if let Some(ops) = jwk.key_ops.as_ref()
        && !ops.iter().any(|op| op == "verify")
    {
        return Ok(None);
    }

    let alg = match jwk.alg.as_deref() {
        Some(alg_str) => match JwtAlgorithm::from_jwt_alg(alg_str) {
            Some(a) => Some(a),
            None => return Ok(None),
        },
        None => None,
    };

    let material = match jwk.kty.as_str() {
        #[cfg(feature = "jwt-rsa")]
        "RSA" => {
            let n_b64 = jwk
                .n
                .as_deref()
                .ok_or_else(|| "RSA JWK missing 'n'".to_owned())?;
            let e_b64 = jwk
                .e
                .as_deref()
                .ok_or_else(|| "RSA JWK missing 'e'".to_owned())?;
            let n_bytes = URL_SAFE_NO_PAD
                .decode(n_b64)
                .map_err(|e| format!("invalid RSA JWK 'n': {e}"))?;
            let e_bytes = URL_SAFE_NO_PAD
                .decode(e_b64)
                .map_err(|e| format!("invalid RSA JWK 'e': {e}"))?;
            // Why: strip leading zero bytes before checking the 2048-bit floor so a weak
            // RSA modulus (e.g. 1024-bit) padded with leading zeros cannot bypass
            // `MIN_RSA_MODULUS_BYTES` (`RC-16`).
            let significant_n = match n_bytes.iter().position(|&b| b != 0) {
                Some(pos) => &n_bytes[pos..],
                None => &[],
            };
            if significant_n.len() < MIN_RSA_MODULUS_BYTES
                || n_bytes.len() > MAX_RSA_MODULUS_BYTES
                || e_bytes.is_empty()
            {
                return Err("invalid RSA JWK modulus or exponent".to_owned());
            }
            let n = BoxedUint::from_be_slice_vartime(&n_bytes);
            let e = BoxedUint::from_be_slice_vartime(&e_bytes);
            let pk = RsaPublicKey::new(n, e)
                .map_err(|err| format!("invalid RSA JWK key material: {err}"))?;
            KeyMaterial::Rsa(pk)
        }
        #[cfg(feature = "jwt-ecdsa")]
        "EC" => {
            let crv = jwk
                .crv
                .as_deref()
                .ok_or_else(|| "EC JWK missing 'crv'".to_owned())?;
            let coord_len = match crv {
                "P-256" => 32,
                "P-384" => 48,
                _ => return Ok(None),
            };
            let x_b64 = jwk
                .x
                .as_deref()
                .ok_or_else(|| "EC JWK missing 'x'".to_owned())?;
            let y_b64 = jwk
                .y
                .as_deref()
                .ok_or_else(|| "EC JWK missing 'y'".to_owned())?;
            let x = URL_SAFE_NO_PAD
                .decode(x_b64)
                .map_err(|e| format!("invalid EC JWK 'x': {e}"))?;
            let y = URL_SAFE_NO_PAD
                .decode(y_b64)
                .map_err(|e| format!("invalid EC JWK 'y': {e}"))?;
            if x.len() != coord_len || y.len() != coord_len {
                return Err("invalid EC JWK coordinate length".to_owned());
            }
            let mut sec1 = Vec::with_capacity(1 + 2 * coord_len);
            sec1.push(0x04);
            sec1.extend_from_slice(&x);
            sec1.extend_from_slice(&y);
            match crv {
                "P-256" => {
                    let vk = P256VerifyingKey::from_sec1_bytes(&sec1)
                        .map_err(|e| format!("invalid P-256 JWK point: {e}"))?;
                    KeyMaterial::EcP256(vk)
                }
                "P-384" => {
                    let vk = P384VerifyingKey::from_sec1_bytes(&sec1)
                        .map_err(|e| format!("invalid P-384 JWK point: {e}"))?;
                    KeyMaterial::EcP384(vk)
                }
                _ => return Err("unsupported EC JWK curve".to_owned()),
            }
        }
        "oct" => {
            let k_b64 = jwk
                .k
                .as_deref()
                .ok_or_else(|| "oct JWK missing 'k'".to_owned())?;
            let k = URL_SAFE_NO_PAD
                .decode(k_b64)
                .map_err(|e| format!("invalid oct JWK 'k': {e}"))?;
            if k.is_empty() {
                return Err("oct JWK 'k' cannot be empty".to_owned());
            }
            KeyMaterial::Hmac(Zeroizing::new(k))
        }
        _ => return Ok(None),
    };

    Ok(Some(ParsedKey {
        kid: jwk.kid.clone(),
        alg,
        material,
    }))
}

fn parse_jwk_set(jwk_set: &JwkSet) -> Result<Vec<ParsedKey>, AuthError> {
    let mut parsed = Vec::new();
    let mut last_error: Option<String> = None;
    for jwk in &jwk_set.keys {
        match parse_single_jwk(jwk) {
            Ok(Some(key)) => parsed.push(key),
            Ok(None) => {}
            Err(reason) => {
                // Why: a single malformed or unsupported JWK in an IdP's keyset must
                // not poison all other valid keys during rotation (`RC-18`). Skip it
                // with a warning and fail only if zero valid keys remain.
                tracing::warn!(
                    kid = jwk.kid.as_deref().unwrap_or("<none>"),
                    kty = jwk.kty.as_str(),
                    error = %reason,
                    "skipping malformed JWK in keyset"
                );
                last_error = Some(reason);
            }
        }
    }
    if parsed.is_empty()
        && let Some(err) = last_error
    {
        return Err(AuthError::InvalidCredentials(err));
    }
    Ok(parsed)
}

#[derive(Default)]
struct JwksCache {
    keys: Vec<ParsedKey>,
    fetched_at: Option<MonotonicInstant>,
    last_refresh_attempt: Option<MonotonicInstant>,
}

struct DynamicJwks {
    fetcher: Box<dyn JwksFetcher>,
    cache_ttl: Duration,
    min_refresh_interval: Duration,
    cache: RwLock<JwksCache>,
    refresh_lock: tokio::sync::Mutex<()>,
}

enum VerifierBackend {
    StaticHmac(Zeroizing<Vec<u8>>),
    StaticKeys(Vec<ParsedKey>),
    Dynamic(Arc<DynamicJwks>),
}

/// Verifies JWTs against static keys or a cached [`JwksFetcher`].
pub struct JwtVerifier {
    backend: VerifierBackend,
    config: JwtValidationConfig,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for JwtVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JwtVerifier")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    kid: Option<String>,
    crit: Option<Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AudienceClaim {
    Single(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct RawJwtClaims {
    sub: Option<String>,
    iss: Option<String>,
    aud: Option<AudienceClaim>,
    exp: Option<u64>,
    nbf: Option<u64>,
    iat: Option<u64>,
    jti: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl JwtVerifier {
    fn validate_config(config: &JwtValidationConfig) -> Result<(), AuthError> {
        if config.allowed_algorithms.is_empty() {
            return Err(AuthError::InvalidCredentials(
                "JwtValidationConfig::allowed_algorithms must be non-empty".to_owned(),
            ));
        }
        Ok(())
    }

    /// Creates a verifier using a static HMAC secret.
    pub fn from_hmac_secret(
        secret: impl AsRef<[u8]>,
        config: JwtValidationConfig,
    ) -> Result<Self, AuthError> {
        Self::validate_config(&config)?;
        let secret = secret.as_ref();
        if secret.is_empty() {
            return Err(AuthError::InvalidCredentials(
                "HMAC secret cannot be empty".to_owned(),
            ));
        }
        if !config.allowed_algorithms.iter().all(|a| a.is_hmac()) {
            return Err(AuthError::InvalidCredentials(
                "from_hmac_secret only supports HMAC algorithms".to_owned(),
            ));
        }
        Ok(Self {
            backend: VerifierBackend::StaticHmac(Zeroizing::new(secret.to_vec())),
            config,
            clock: Arc::new(SystemClock),
        })
    }

    /// Creates a verifier using a static [`JwkSet`].
    pub fn from_jwk_set(jwk_set: JwkSet, config: JwtValidationConfig) -> Result<Self, AuthError> {
        Self::validate_config(&config)?;
        let keys = parse_jwk_set(&jwk_set)?;
        Ok(Self {
            backend: VerifierBackend::StaticKeys(keys),
            config,
            clock: Arc::new(SystemClock),
        })
    }

    /// Creates a verifier backed by a [`JwksFetcher`] with TTL caching and miss rate-limiting.
    pub fn from_jwks_fetcher(
        fetcher: impl JwksFetcher,
        config: JwtValidationConfig,
        cache_ttl: Duration,
        min_refresh_interval: Duration,
    ) -> Result<Self, AuthError> {
        Self::validate_config(&config)?;
        Ok(Self {
            backend: VerifierBackend::Dynamic(Arc::new(DynamicJwks {
                fetcher: Box::new(fetcher),
                cache_ttl,
                min_refresh_interval,
                cache: RwLock::new(JwksCache::default()),
                refresh_lock: tokio::sync::Mutex::new(()),
            })),
            config,
            clock: Arc::new(SystemClock),
        })
    }

    /// Uses `clock` for JWKS cache TTL and refresh backoff.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Current epoch seconds from the verifier's clock.
    pub fn now_epoch_secs(&self) -> u64 {
        self.clock.now().timestamp().max(0) as u64
    }

    /// Verifies a compact JWT string at `now_epoch_sec`.
    pub async fn verify(&self, token: &str, now_epoch_sec: u64) -> Result<JwtClaims, AuthError> {
        let mut parts = token.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(AuthError::InvalidCredentials("malformed JWT".to_owned()));
        };

        if header_b64.is_empty() || payload_b64.is_empty() {
            return Err(AuthError::InvalidCredentials("malformed JWT".to_owned()));
        }

        let header_bytes = URL_SAFE_NO_PAD.decode(header_b64).map_err(|e| {
            tracing::debug!(error = %e, "failed to decode JWT header");
            AuthError::InvalidCredentials("invalid JWT header".to_owned())
        })?;
        let header: JwtHeader = serde_json::from_slice(&header_bytes).map_err(|e| {
            tracing::debug!(error = %e, "failed to parse JWT header JSON");
            AuthError::InvalidCredentials("invalid JWT header JSON".to_owned())
        })?;

        // RFC 7515 §4.1.11: reject any JWT containing a non-empty `crit` header parameter.
        if let Some(crit) = &header.crit
            && !matches!(crit, Value::Array(arr) if arr.is_empty())
        {
            return Err(AuthError::InvalidCredentials(
                "unsupported critical JWT header".to_owned(),
            ));
        }

        let alg = JwtAlgorithm::from_jwt_alg(&header.alg).ok_or_else(|| {
            AuthError::InvalidCredentials(format!("unsupported JWT algorithm '{}'", header.alg))
        })?;
        if !self.config.allowed_algorithms.contains(&alg) {
            return Err(AuthError::InvalidCredentials(format!(
                "disallowed JWT algorithm '{}'",
                alg.as_jwt_alg()
            )));
        }

        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|e| {
            tracing::debug!(error = %e, "failed to decode JWT signature");
            AuthError::InvalidCredentials("invalid JWT signature".to_owned())
        })?;
        let signing_input = format!("{header_b64}.{payload_b64}");

        self.verify_signature(
            alg,
            header.kid.as_deref(),
            signing_input.as_bytes(),
            &sig_bytes,
        )
        .await?;

        let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|e| {
            tracing::debug!(error = %e, "failed to decode JWT payload");
            AuthError::InvalidCredentials("invalid JWT payload".to_owned())
        })?;
        let raw: RawJwtClaims = serde_json::from_slice(&payload_bytes).map_err(|e| {
            tracing::debug!(error = %e, "failed to parse JWT claims JSON");
            AuthError::InvalidCredentials("invalid JWT claims JSON".to_owned())
        })?;

        let aud = match raw.aud {
            Some(AudienceClaim::Single(s)) => vec![s],
            Some(AudienceClaim::Many(v)) => v,
            None => Vec::new(),
        };

        let claims = JwtClaims {
            sub: raw.sub,
            iss: raw.iss,
            aud,
            exp: raw.exp,
            nbf: raw.nbf,
            iat: raw.iat,
            jti: raw.jti,
            extra: raw.extra,
        };

        self.validate_claims(&claims, now_epoch_sec)?;
        Ok(claims)
    }

    async fn verify_signature(
        &self,
        alg: JwtAlgorithm,
        kid: Option<&str>,
        signing_input: &[u8],
        sig_bytes: &[u8],
    ) -> Result<(), AuthError> {
        match &self.backend {
            VerifierBackend::StaticHmac(secret) => {
                let key = ParsedKey {
                    kid: None,
                    alg: None,
                    material: KeyMaterial::Hmac(secret.clone()),
                };
                if key.verify(alg, signing_input, sig_bytes) {
                    Ok(())
                } else {
                    Err(AuthError::InvalidCredentials(
                        "invalid JWT signature".to_owned(),
                    ))
                }
            }
            VerifierBackend::StaticKeys(keys) => {
                verify_with_key_slice(keys, alg, kid, signing_input, sig_bytes)
            }
            VerifierBackend::Dynamic(dynamic) => {
                Self::verify_dynamic(dynamic, alg, kid, signing_input, sig_bytes, &*self.clock)
                    .await
            }
        }
    }

    async fn verify_dynamic(
        dynamic: &DynamicJwks,
        alg: JwtAlgorithm,
        kid: Option<&str>,
        signing_input: &[u8],
        sig_bytes: &[u8],
        clock: &dyn Clock,
    ) -> Result<(), AuthError> {
        let now = clock.monotonic_now();
        let needs_initial_or_ttl_refresh = {
            let cache = dynamic.cache.read().await;
            let ttl_expired = cache
                .fetched_at
                .is_none_or(|fetched| now.saturating_duration_since(fetched) >= dynamic.cache_ttl);
            let backoff_elapsed = cache.last_refresh_attempt.is_none_or(|last| {
                now.saturating_duration_since(last) >= dynamic.min_refresh_interval
            });
            ttl_expired && backoff_elapsed
        };

        if needs_initial_or_ttl_refresh {
            let _refresh_guard = dynamic.refresh_lock.lock().await;
            let (should_fetch, has_cached_keys) = {
                let cache = dynamic.cache.read().await;
                let now_w = clock.monotonic_now();
                let ttl_expired = cache.fetched_at.is_none_or(|fetched| {
                    now_w.saturating_duration_since(fetched) >= dynamic.cache_ttl
                });
                let backoff_elapsed = cache.last_refresh_attempt.is_none_or(|last| {
                    now_w.saturating_duration_since(last) >= dynamic.min_refresh_interval
                });
                (ttl_expired && backoff_elapsed, !cache.keys.is_empty())
            };
            if should_fetch {
                // Why: perform network I/O with NO lock held on `cache` so concurrent
                // verifications for already-cached keys remain non-blocking while a
                // refresh is in flight. Stamp `last_refresh_attempt` AFTER the fetch
                // completes so slow timeouts still back off for the full `min_refresh_interval`
                // (`P2-18`).
                let fetch_result = dynamic
                    .fetcher
                    .fetch_jwks()
                    .await
                    .and_then(|set| parse_jwk_set(&set));
                let completed_at = clock.monotonic_now();
                let mut cache = dynamic.cache.write().await;
                cache.last_refresh_attempt = Some(completed_at);
                match fetch_result {
                    Ok(parsed) => {
                        cache.keys = parsed;
                        cache.fetched_at = Some(completed_at);
                    }
                    Err(err) => {
                        if !has_cached_keys {
                            return Err(err);
                        }
                        // Why: serve stale cached keys consistently on BOTH the failing
                        // refresh request and subsequent requests during the backoff window
                        // rather than failing only the first request (`P2-18`).
                        tracing::warn!(
                            error = %err,
                            "JWKS TTL refresh failed; continuing with cached keys until backoff expires"
                        );
                    }
                }
            }
        }

        // Fast path under read lock.
        {
            let cache = dynamic.cache.read().await;
            let has_candidate = has_key_candidate(&cache.keys, alg, kid);
            if has_candidate {
                return verify_with_key_slice(&cache.keys, alg, kid, signing_input, sig_bytes);
            }
        }

        // Absent `kid` never triggers a JWKS refresh; fail closed.
        let Some(kid_str) = kid else {
            return Err(AuthError::InvalidCredentials(
                "no unambiguous JWK for token without kid".to_owned(),
            ));
        };

        // Unknown `kid`: rate-limited forced refresh to prevent cache-miss DoS amplification.
        {
            let _refresh_guard = dynamic.refresh_lock.lock().await;
            let should_fetch = {
                let cache = dynamic.cache.read().await;
                if has_key_candidate(&cache.keys, alg, Some(kid_str)) {
                    false
                } else {
                    let now_w = clock.monotonic_now();
                    cache.last_refresh_attempt.is_none_or(|last| {
                        now_w.saturating_duration_since(last) >= dynamic.min_refresh_interval
                    })
                }
            };

            if should_fetch {
                let fetch_result = dynamic
                    .fetcher
                    .fetch_jwks()
                    .await
                    .and_then(|set| parse_jwk_set(&set));
                let completed_at = clock.monotonic_now();
                let mut cache = dynamic.cache.write().await;
                cache.last_refresh_attempt = Some(completed_at);
                let parsed = fetch_result?;
                cache.keys = parsed;
                cache.fetched_at = Some(completed_at);
            }
        }

        let cache = dynamic.cache.read().await;
        verify_with_key_slice(&cache.keys, alg, Some(kid_str), signing_input, sig_bytes)
    }

    fn validate_claims(&self, claims: &JwtClaims, now_epoch_sec: u64) -> Result<(), AuthError> {
        if self.config.require_exp && claims.exp.is_none() {
            return Err(AuthError::InvalidCredentials(
                "missing exp claim".to_owned(),
            ));
        }
        if let Some(exp) = claims.exp
            && now_epoch_sec >= exp.saturating_add(self.config.leeway_secs)
        {
            return Err(AuthError::Expired);
        }

        if let Some(nbf) = claims.nbf
            && now_epoch_sec.saturating_add(self.config.leeway_secs) < nbf
        {
            return Err(AuthError::InvalidCredentials(
                "token not yet valid".to_owned(),
            ));
        }

        if self.config.require_sub && claims.sub.as_deref().is_none_or(str::is_empty) {
            return Err(AuthError::InvalidCredentials(
                "missing sub claim".to_owned(),
            ));
        }

        if !self.config.expected_issuers.is_empty() {
            let valid_iss = claims
                .iss
                .as_ref()
                .is_some_and(|iss| self.config.expected_issuers.iter().any(|e| e == iss));
            if !valid_iss {
                return Err(AuthError::InvalidCredentials(
                    "invalid JWT issuer".to_owned(),
                ));
            }
        }

        if !self.config.expected_audiences.is_empty() {
            let valid_aud = claims
                .aud
                .iter()
                .any(|a| self.config.expected_audiences.iter().any(|e| e == a));
            if !valid_aud {
                return Err(AuthError::InvalidCredentials(
                    "invalid JWT audience".to_owned(),
                ));
            }
        }

        Ok(())
    }
}

fn has_key_candidate(keys: &[ParsedKey], alg: JwtAlgorithm, kid: Option<&str>) -> bool {
    match kid {
        Some(kid) => keys
            .iter()
            .any(|k| k.kid.as_deref() == Some(kid) && k.is_compatible_with(alg)),
        None => keys.iter().filter(|k| k.is_compatible_with(alg)).count() == 1,
    }
}

fn verify_with_key_slice(
    keys: &[ParsedKey],
    alg: JwtAlgorithm,
    kid: Option<&str>,
    signing_input: &[u8],
    sig_bytes: &[u8],
) -> Result<(), AuthError> {
    match kid {
        Some(kid) => {
            let mut matched = keys
                .iter()
                .filter(|k| k.kid.as_deref() == Some(kid) && k.is_compatible_with(alg))
                .peekable();
            if matched.peek().is_none() {
                return Err(AuthError::InvalidCredentials(format!(
                    "no matching JWK for kid '{kid}'"
                )));
            }
            for key in matched {
                if key.verify(alg, signing_input, sig_bytes) {
                    return Ok(());
                }
            }
            Err(AuthError::InvalidCredentials(
                "invalid JWT signature".to_owned(),
            ))
        }
        None => {
            let mut compat = keys.iter().filter(|k| k.is_compatible_with(alg));
            let Some(only_key) = compat.next() else {
                return Err(AuthError::InvalidCredentials(
                    "no compatible JWK for token without kid".to_owned(),
                ));
            };
            if compat.next().is_some() {
                return Err(AuthError::InvalidCredentials(
                    "ambiguous JWKs for token without kid".to_owned(),
                ));
            }
            if only_key.verify(alg, signing_input, sig_bytes) {
                Ok(())
            } else {
                Err(AuthError::InvalidCredentials(
                    "invalid JWT signature".to_owned(),
                ))
            }
        }
    }
}

/// Reqwest-backed [`JwksFetcher`] (enabled by feature `http-client`).
#[cfg(feature = "http-client")]
#[derive(Debug, Clone)]
pub struct ReqwestJwksFetcher {
    jwks_url: String,
    allow_http: bool,
    timeout: Duration,
    max_bytes: usize,
    allowed_ports: Vec<u16>,
    /// One pooled client per fetcher: rebuilding it per request threw away the
    /// connection pool and the TLS session cache.
    client: Option<reqwest::Client>,
}

#[cfg(feature = "http-client")]
impl ReqwestJwksFetcher {
    /// Creates a new [`ReqwestJwksFetcher`] enforcing HTTPS by default.
    pub fn new(jwks_url: impl Into<String>) -> Result<Self, AuthError> {
        let jwks_url = jwks_url.into();
        let parsed = url::Url::parse(&jwks_url)
            .map_err(|e| AuthError::InvalidCredentials(format!("invalid JWKS URL: {e}")))?;
        if parsed.scheme() != "https" {
            return Err(AuthError::InvalidCredentials(
                "JWKS URL must use HTTPS".to_owned(),
            ));
        }
        if parsed.username() != "" || parsed.password().is_some() {
            return Err(AuthError::InvalidCredentials(
                "JWKS URL must not contain userinfo".to_owned(),
            ));
        }
        Ok(Self {
            jwks_url,
            allow_http: false,
            timeout: DEFAULT_JWKS_TIMEOUT,
            max_bytes: MAX_JWKS_RESPONSE_BYTES,
            allowed_ports: crate::auth::ssrf::DEFAULT_ALLOWED_AUTH_PORTS.to_vec(),
            client: None,
        })
    }

    /// Restricts (or widens) the outbound auth ports, default `[443]`.
    pub fn with_allowed_ports(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
        self.allowed_ports = ports.into_iter().collect();
        self
    }

    /// Allows plain HTTP URLs for local tests only.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn allow_http_for_tests(mut self) -> Self {
        self.allow_http = true;
        self
    }

    /// Creates a fetcher over plain HTTP for local tests only.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_http_for_tests(jwks_url: impl Into<String>) -> Result<Self, AuthError> {
        let jwks_url = jwks_url.into();
        url::Url::parse(&jwks_url)
            .map_err(|e| AuthError::InvalidCredentials(format!("invalid JWKS URL: {e}")))?;
        Ok(Self {
            jwks_url,
            allow_http: true,
            timeout: DEFAULT_JWKS_TIMEOUT,
            max_bytes: MAX_JWKS_RESPONSE_BYTES,
            allowed_ports: crate::auth::ssrf::DEFAULT_ALLOWED_AUTH_PORTS.to_vec(),
            client: None,
        })
    }
}

#[cfg(feature = "http-client")]
impl JwksFetcher for ReqwestJwksFetcher {
    fn fetch_jwks(&self) -> BoxFuture<'_, Result<JwkSet, AuthError>> {
        Box::pin(async move {
            let parsed = url::Url::parse(&self.jwks_url)
                .map_err(|e| AuthError::InvalidCredentials(format!("invalid JWKS URL: {e}")))?;
            crate::auth::ssrf::validate_outbound_url_with_ports(
                &parsed,
                self.allow_http,
                "JWKS URL",
                &self.allowed_ports,
            )?;

            let client = match &self.client {
                Some(client) => client.clone(),
                None => crate::auth::ssrf::build_hardened_client(self.timeout, self.allow_http)?,
            };

            let resp = client
                .get(parsed)
                .send()
                .await
                .map_err(|e| AuthError::ProviderError(format!("JWKS fetch failed: {e}")))?;
            if resp.status().is_redirection() {
                return Err(AuthError::ProviderError(format!(
                    "JWKS redirect rejected: HTTP {}",
                    resp.status().as_u16()
                )));
            }
            let mut resp = resp
                .error_for_status()
                .map_err(|e| AuthError::ProviderError(format!("JWKS HTTP error: {e}")))?;

            if let Some(len) = resp.content_length()
                && len > self.max_bytes as u64
            {
                return Err(AuthError::ProviderError(
                    "JWKS response exceeds maximum size".to_owned(),
                ));
            }

            let mut body = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| AuthError::ProviderError(format!("JWKS read failed: {e}")))?
            {
                if body.len().saturating_add(chunk.len()) > self.max_bytes {
                    return Err(AuthError::ProviderError(
                        "JWKS response exceeds maximum size".to_owned(),
                    ));
                }
                body.extend_from_slice(&chunk);
            }

            serde_json::from_slice::<JwkSet>(&body)
                .map_err(|e| AuthError::ProviderError(format!("invalid JWKS JSON: {e}")))
        })
    }
}

/// Builds an HS256 JWK for tests.
#[cfg(any(test, feature = "test-utils"))]
pub fn hs256_jwk_for_tests(secret: &[u8], kid: &str) -> Jwk {
    Jwk {
        kty: "oct".to_owned(),
        kid: Some(kid.to_owned()),
        key_use: Some("sig".to_owned()),
        key_ops: Some(vec!["verify".to_owned()]),
        alg: Some("HS256".to_owned()),
        n: None,
        e: None,
        crv: None,
        x: None,
        y: None,
        k: Some(URL_SAFE_NO_PAD.encode(secret)),
    }
}

/// An ephemeral ES256 signing key with its JWK for tests.
#[cfg(all(any(test, feature = "test-utils"), feature = "jwt-ecdsa"))]
#[derive(Clone)]
pub struct Es256TestKey {
    signing: p256::ecdsa::SigningKey,
    jwk: Jwk,
}

#[cfg(all(any(test, feature = "test-utils"), feature = "jwt-ecdsa"))]
impl Es256TestKey {
    /// Generates a random P-256 key with `kid`.
    pub fn generate(kid: &str) -> Self {
        let mut bytes = [0u8; 32];
        rume_foundation::id::fill_bytes(&mut bytes);
        let signing =
            p256::ecdsa::SigningKey::from_bytes(&bytes.into()).expect("valid P-256 scalar");
        let sec1 = signing.verifying_key().to_sec1_point(false);
        let sec1 = sec1.as_bytes();
        let jwk = Jwk {
            kty: "EC".to_owned(),
            kid: Some(kid.to_owned()),
            key_use: Some("sig".to_owned()),
            key_ops: Some(vec!["verify".to_owned()]),
            alg: Some("ES256".to_owned()),
            n: None,
            e: None,
            crv: Some("P-256".to_owned()),
            x: Some(URL_SAFE_NO_PAD.encode(&sec1[1..33])),
            y: Some(URL_SAFE_NO_PAD.encode(&sec1[33..65])),
            k: None,
        };
        Self { signing, jwk }
    }

    /// Returns the public JWK.
    pub fn jwk(&self) -> Jwk {
        self.jwk.clone()
    }

    /// Signs `claims` with ES256.
    pub fn sign(&self, claims: &Value) -> Result<String, AuthError> {
        let header = serde_json::json!({
            "alg": "ES256",
            "typ": "JWT",
            "kid": self.jwk.kid,
        });
        let encode = |value: &Value| {
            serde_json::to_vec(value)
                .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
                .map_err(|e| AuthError::ProviderError(format!("JWT serialization failed: {e}")))
        };
        let input = format!("{}.{}", encode(&header)?, encode(claims)?);
        let signature: p256::ecdsa::Signature =
            signature::Signer::sign(&self.signing, input.as_bytes());
        Ok(format!(
            "{input}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        ))
    }
}

/// Signs `claims` with HS256 for tests.
#[cfg(any(test, feature = "test-utils"))]
pub fn sign_hs256_for_tests(
    secret: &[u8],
    kid: Option<&str>,
    claims: &Value,
) -> Result<String, AuthError> {
    let header = serde_json::json!({
        "alg": "HS256",
        "typ": "JWT",
        "kid": kid,
    });
    let encode = |value: &Value| {
        serde_json::to_vec(value)
            .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
            .map_err(|e| AuthError::ProviderError(format!("JWT serialization failed: {e}")))
    };
    let input = format!("{}.{}", encode(&header)?, encode(claims)?);
    let mut mac = Hmac::<Sha256>::new_from_slice(secret)
        .map_err(|e| AuthError::ProviderError(format!("invalid HMAC key: {e}")))?;
    mac.update(input.as_bytes());
    Ok(format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    ))
}

#[cfg(test)]
#[path = "jwt_tests.rs"]
mod tests;
