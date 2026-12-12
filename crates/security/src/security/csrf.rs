//! CSRF protection middleware using double-submit cookies, HMAC token signing, and constant-time token comparison.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use thiserror::Error;
use tower::{Layer, Service};
use zeroize::Zeroizing;

use crate::auth::identity::AuthUser;
use crate::auth::session::Session;
use rume_foundation::error::AppError;
use rume_foundation::time::{Clock, SystemClock};
use rume_foundation::util::safe_equal;

/// Maximum number of matching CSRF cookie candidates inspected per request.
const MAX_CSRF_COOKIE_CANDIDATES: usize = 8;
/// Minimum HMAC secret length in bytes (256 bits) required for CSRF signing (`RC-03`).
pub const MIN_CSRF_SECRET_LEN: usize = 32;
/// Default CSRF token lifetime (12 hours).
const DEFAULT_CSRF_TOKEN_TTL: Duration = Duration::from_secs(12 * 3600);
/// Default session cookie name used to derive per-session CSRF binding context.
/// Fallback binding context used by the standalone token helpers.
const ANON_BINDING_CONTEXT: &str = "anon";
/// Server-issued HttpOnly cookie carrying the anonymous browser binding token.
const ANON_BINDING_COOKIE: &str = "__rume_csrf_anon";
/// Small clock-skew tolerance for tokens issued slightly in the future on a peer node.
const CLOCK_SKEW_TOLERANCE_SECS: u64 = 60;

/// Configuration error returned when constructing [`CsrfConfig`] or [`CsrfLayer`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CsrfConfigError {
    /// Provided HMAC secret is shorter than [`MIN_CSRF_SECRET_LEN`] bytes.
    #[error(
        "CSRF HMAC secret must be at least {min} bytes (got {actual}); supply a high-entropy shared key or use with_random_secret()"
    )]
    SecretTooShort {
        /// Minimum accepted secret length.
        min: usize,
        /// Length of the supplied secret.
        actual: usize,
    },
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Cookie `SameSite` policy.
///
/// `None` is only representable together with a `Secure` cookie: the constructor
/// and [`CsrfConfig::with_same_site`] force `Secure` for it, matching browser
/// requirements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SameSitePolicy {
    /// Send the cookie only on same-site requests.
    #[default]
    Strict,
    /// Send the cookie on same-site and top-level cross-site navigations.
    Lax,
    /// Send the cookie on all requests; requires `Secure`.
    None,
}

impl SameSitePolicy {
    /// Parses a `SameSite` value (case-insensitive), defaulting to [`Self::Strict`].
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "lax" => Self::Lax,
            "none" => Self::None,
            _ => Self::Strict,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Lax => "Lax",
            Self::None => "None",
        }
    }

    fn requires_secure(self) -> bool {
        matches!(self, Self::None)
    }
}

/// CSRF protection configuration.
///
/// Fields are private and every value is validated on construction, so an
/// invalid secret length or `SameSite=None` without `Secure` cannot be built.
#[derive(Clone, Debug)]
pub struct CsrfConfig {
    header_name: String,
    cookie_name: String,
    exempt_prefixes: BTreeSet<String>,
    /// Optional secret key for HMAC-signing tokens to defeat subdomain cookie tossing.
    secret: Option<rume_foundation::util::Redacted<Zeroizing<Vec<u8>>>>,
    token_ttl: Duration,
    allow_unauthenticated: bool,
    auto_inject_cookie: bool,
    cookie_path: String,
    cookie_same_site: SameSitePolicy,
    cookie_secure: bool,
    cookie_http_only: bool,
    clock: Arc<dyn Clock>,
}

impl CsrfConfig {
    /// Creates a CSRF configuration signed with `secret` (minimum
    /// [`MIN_CSRF_SECRET_LEN`] bytes).
    pub fn signed(secret: impl Into<Vec<u8>>) -> Result<Self, CsrfConfigError> {
        Self::base().with_secret(secret)
    }

    /// Creates an HMAC-less double-submit configuration.
    ///
    /// This is only safe when the cookie cannot be set by a sibling subdomain;
    /// prefer [`Self::signed`] in production.
    pub fn double_submit() -> Self {
        Self {
            allow_unauthenticated: true,
            ..Self::base()
        }
    }
}

impl CsrfConfig {
    /// Shared defaults for the explicit constructors.
    fn base() -> Self {
        Self {
            header_name: "x-csrf-token".to_string(),
            cookie_name: "csrf_token".to_string(),
            exempt_prefixes: BTreeSet::new(),
            secret: None,
            token_ttl: DEFAULT_CSRF_TOKEN_TTL,
            allow_unauthenticated: false,
            auto_inject_cookie: false,
            cookie_path: "/".to_string(),
            cookie_same_site: SameSitePolicy::Strict,
            cookie_secure: true,
            cookie_http_only: false,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` for token issuance and expiry checks.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    fn now_epoch_secs(&self) -> u64 {
        self.clock.now().timestamp().max(0) as u64
    }
}

impl CsrfConfig {
    /// Sets custom header name.
    pub fn with_header(mut self, header: impl Into<String>) -> Self {
        self.header_name = header.into().to_lowercase();
        self
    }

    /// Sets custom cookie name.
    pub fn with_cookie(mut self, cookie: impl Into<String>) -> Self {
        self.cookie_name = cookie.into();
        self
    }

    /// Adds an exempt path prefix (e.g. `/api/webhooks`).
    pub fn exempt(mut self, prefix: impl Into<String>) -> Self {
        self.exempt_prefixes.insert(prefix.into());
        self
    }

    /// Sets an HMAC secret key for token signing and validation, preventing subdomain cookie tossing.
    ///
    /// Deployments must supply a high-entropy shared key of at least [`MIN_CSRF_SECRET_LEN`] (32)
    /// bytes; use [`CsrfConfig::with_random_secret`] as an explicit alternative for single-instance
    /// setups.
    pub fn with_secret(mut self, secret: impl Into<Vec<u8>>) -> Result<Self, CsrfConfigError> {
        let secret = secret.into();
        if secret.len() < MIN_CSRF_SECRET_LEN {
            return Err(CsrfConfigError::SecretTooShort {
                min: MIN_CSRF_SECRET_LEN,
                actual: secret.len(),
            });
        }
        self.secret = Some(rume_foundation::util::Redacted::new(Zeroizing::new(secret)));
        Ok(self)
    }

    /// Sets the CSRF token TTL (default: 12 hours).
    pub fn with_token_ttl(mut self, ttl: Duration) -> Self {
        self.token_ttl = ttl;
        self
    }

    /// Auto-generates a cryptographically strong 32-byte HMAC secret for token signing.
    pub fn with_random_secret(mut self) -> Self {
        let mut secret = Vec::with_capacity(32);
        secret.extend_from_slice(rume_foundation::id::uuid_v4().as_bytes());
        secret.extend_from_slice(rume_foundation::id::uuid_v4().as_bytes());
        self.secret = Some(rume_foundation::util::Redacted::new(Zeroizing::new(secret)));
        self
    }

    /// Explicitly allow unauthenticated double-submit tokens when running without an HMAC secret.
    /// In production, tokens without HMAC signing permit subdomain cookie-tossing attacks.
    pub fn allow_unauthenticated(mut self, allow: bool) -> Self {
        self.allow_unauthenticated = allow;
        self
    }

    /// Enables or disables automatic cookie injection on safe requests (`GET`, `HEAD`, `OPTIONS`, `TRACE`).
    pub fn with_auto_inject_cookie(mut self, auto_inject: bool) -> Self {
        self.auto_inject_cookie = auto_inject;
        self
    }

    /// Sets the cookie path attribute (default: `/`).
    pub fn with_cookie_path(mut self, path: impl Into<String>) -> Self {
        self.cookie_path = path.into();
        self
    }

    /// Sets the cookie SameSite attribute (default: `Strict`).
    ///
    /// `SameSite=None` forces the `Secure` flag on. Use
    /// [`SameSitePolicy::parse`] to map a configured string explicitly; invalid
    /// values are never silently accepted here.
    pub fn with_same_site(mut self, same_site: SameSitePolicy) -> Self {
        self.cookie_same_site = same_site;
        if self.cookie_same_site.requires_secure() {
            self.cookie_secure = true;
        }
        self
    }

    /// Sets the cookie Secure flag.
    ///
    /// Ignored (`true` retained) when the SameSite policy is [`SameSitePolicy::None`].
    pub fn with_secure(mut self, secure: bool) -> Self {
        if !secure && self.cookie_same_site.requires_secure() {
            tracing::warn!("SameSite=None requires Secure; ignoring with_secure(false)");
            return self;
        }
        self.cookie_secure = secure;
        self
    }

    /// Sets the cookie HttpOnly flag.
    pub fn with_http_only(mut self, http_only: bool) -> Self {
        self.cookie_http_only = http_only;
        self
    }

    /// Generates a cryptographically strong CSRF token bound to the anonymous (`"anon"`)
    /// binding context.
    ///
    /// For full subdomain cookie-tossing protection on authenticated/session-bearing requests,
    /// prefer [`Self::generate_token_for_session`].
    // Why: Tokens are represented as plain `String`/`&str` values (no `CsrfToken` wrapper struct)
    // because `CsrfService` reads and compares raw header and cookie strings directly.
    pub fn generate_token(&self) -> String {
        self.generate_token_for_session(ANON_BINDING_CONTEXT)
    }

    /// Generates a cryptographically strong CSRF token bound to `session_id` and the current
    /// timestamp (`{nonce}.{issued_at_hex}.{sig_hex}` when HMAC secret is configured).
    pub fn generate_token_for_session(&self, session_id: &str) -> String {
        self.generate_token_at(session_id, self.now_epoch_secs())
    }

    fn generate_token_at(&self, binding_context: &str, issued_at_secs: u64) -> String {
        let nonce = rume_foundation::id::uuid_v4().simple().to_string();
        if let Some(secret) = &self.secret {
            let secret = secret.expose_secret();
            let sig = compute_csrf_hmac(secret, binding_context, issued_at_secs, &nonce);
            format!("{nonce}.{issued_at_secs:x}.{sig}")
        } else {
            nonce
        }
    }

    /// Verifies the authenticity, expiry, and signature of a token against the anonymous
    /// (`"anon"`) binding context.
    ///
    /// Fails closed if no secret is configured unless `allow_unauthenticated` is explicitly enabled.
    pub fn verify_token(&self, token: &str) -> bool {
        self.verify_token_for_session(token, ANON_BINDING_CONTEXT)
    }

    /// Verifies the authenticity, session binding, expiry, and signature of a token against
    /// `session_id`.
    ///
    /// Fails closed if no secret is configured unless `allow_unauthenticated` is explicitly enabled.
    pub fn verify_token_for_session(&self, token: &str, session_id: &str) -> bool {
        self.verify_token_at(token, session_id, self.now_epoch_secs())
    }

    fn verify_token_at(&self, token: &str, binding_context: &str, now_secs: u64) -> bool {
        let Some(secret) = &self.secret else {
            return self.allow_unauthenticated && !token.is_empty();
        };
        let secret = secret.expose_secret();
        if secret.len() < MIN_CSRF_SECRET_LEN {
            return false;
        }

        let mut parts = token.split('.');
        let (Some(nonce), Some(issued_at_hex), Some(sig_hex), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        if nonce.is_empty() || issued_at_hex.is_empty() || sig_hex.is_empty() {
            return false;
        }

        let Ok(issued_at_secs) = u64::from_str_radix(issued_at_hex, 16) else {
            return false;
        };

        let ttl_secs = self.token_ttl.as_secs();
        if now_secs > issued_at_secs.saturating_add(ttl_secs) {
            return false;
        }
        if issued_at_secs > now_secs.saturating_add(CLOCK_SKEW_TOLERANCE_SECS) {
            return false;
        }

        let expected = compute_csrf_hmac(secret, binding_context, issued_at_secs, nonce);
        safe_equal(expected.as_bytes(), sig_hex.as_bytes())
    }

    /// Formats a `Set-Cookie` header value for the given CSRF token.
    pub fn make_cookie_header(&self, token: &str) -> String {
        let mut cookie = format!(
            "{}={}; Path={}; SameSite={}",
            self.cookie_name,
            token,
            self.cookie_path,
            self.cookie_same_site.as_str()
        );
        if self.cookie_secure {
            cookie.push_str("; Secure");
        }
        if self.cookie_http_only {
            cookie.push_str("; HttpOnly");
        }
        cookie
    }
}

fn compute_csrf_hmac(
    secret: &[u8],
    binding_context: &str,
    issued_at_secs: u64,
    nonce: &str,
) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;

    // Why: length-prefix `binding_context` and encode `issued_at_secs` as fixed 8-byte
    // big-endian before `nonce` so no delimiter collision can forge a cross-session MAC (`RC-03`).
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC can take key of any size");
    mac.update(&(binding_context.len() as u64).to_be_bytes());
    mac.update(binding_context.as_bytes());
    mac.update(&issued_at_secs.to_be_bytes());
    mac.update(nonce.as_bytes());
    to_hex(&mac.finalize().into_bytes())
}

/// Why a request cannot be bound to a CSRF session context.
#[derive(Debug, PartialEq, Eq)]
enum CsrfBindingError {
    /// More than one distinct anonymous binding cookie was presented.
    ConflictingAnonymousCookies,
    /// No verified identity and no server-issued anonymous binding cookie.
    AnonymousBindingMissing,
}

fn derive_session_binding(req: &Request<Body>) -> Result<String, CsrfBindingError> {
    // Why: bind to the identity the auth layer actually verified. Raw session
    // cookies are client-controlled and may be tossed; deriving from them lets
    // an attacker mint a CSRF token for a victim's identity.
    if let Some(session) = req.extensions().get::<Session>()
        && !session.id.is_empty()
    {
        return Ok(format!("sid:{}", session.id));
    }

    if let Some(user) = req.extensions().get::<AuthUser>()
        && !user.id.is_empty()
    {
        return Ok(format!("uid:{}", user.id));
    }

    // Unauthenticated requests bind to a server-issued random browser token.
    let mut found: Option<&str> = None;
    for header_val in req.headers().get_all(COOKIE) {
        if let Ok(cookies) = header_val.to_str() {
            for pair in cookies.split(';') {
                if let Some((name, value)) = pair.trim().split_once('=')
                    && name == ANON_BINDING_COOKIE
                    && !value.is_empty()
                {
                    if found.is_some_and(|first| first != value) {
                        return Err(CsrfBindingError::ConflictingAnonymousCookies);
                    }
                    found = Some(value);
                }
            }
        }
    }
    match found {
        Some(token) => Ok(format!("anon:{token}")),
        None => Err(CsrfBindingError::AnonymousBindingMissing),
    }
}

fn new_anonymous_token() -> String {
    // Two UUIDv4 values give 244 random bits, more than the 256-bit cookie's
    // practical entropy budget after encoding.
    format!(
        "{}{}",
        rume_foundation::id::uuid_v4().simple(),
        rume_foundation::id::uuid_v4().simple()
    )
}

fn make_anonymous_cookie_header(token: &str, config: &CsrfConfig) -> String {
    let mut header = format!(
        "{ANON_BINDING_COOKIE}={token}; Path={}; HttpOnly; SameSite={}",
        config.cookie_path,
        config.cookie_same_site.as_str()
    );
    if config.cookie_secure {
        header.push_str("; Secure");
    }
    header
}

/// Tower Layer enforcing CSRF token validation on mutating requests.
///
/// Build it with an explicit [`CsrfConfig`] constructor: a signed secret
/// ([`CsrfConfig::signed`]) or an intentionally HMAC-less double-submit setup
/// ([`CsrfConfig::double_submit`]).
#[derive(Debug, Clone)]
pub struct CsrfLayer {
    config: Arc<CsrfConfig>,
}

impl CsrfLayer {
    /// Creates a CSRF protection layer with an explicit HMAC secret of at least
    /// [`MIN_CSRF_SECRET_LEN`] (32) bytes.
    ///
    /// Deployments must supply a high-entropy shared key across all instances
    /// in a multi-instance deployment, otherwise CSRF validation will fail ~50%
    /// of the time behind a load balancer. Use [`CsrfLayer::with_random_secret`]
    /// as the explicit single-instance alternative.
    pub fn new(secret: impl AsRef<[u8]>) -> Result<Self, CsrfConfigError> {
        let config = CsrfConfig::signed(secret.as_ref().to_vec())?;
        Ok(Self::with_config(config))
    }

    /// Creates a CSRF protection layer with an auto-generated 32-byte HMAC secret.
    ///
    /// This is an explicit opt-in. Prefer `CsrfLayer::new(secret)` with a
    /// shared secret in multi-instance deployments.
    pub fn with_random_secret() -> Self {
        Self::with_config(CsrfConfig::base().with_random_secret())
    }

    /// Creates a CSRF protection layer with custom configuration.
    pub fn with_config(config: CsrfConfig) -> Self {
        if config.secret.is_none() && !config.allow_unauthenticated {
            tracing::warn!(
                "CsrfLayer initialized without HMAC secret or allow_unauthenticated; CSRF token verification will fail closed"
            );
        } else if config.secret.is_none() {
            tracing::warn!(
                "CsrfLayer running in unauthenticated mode (allow_unauthenticated=true); tokens will not be protected against subdomain cookie-tossing"
            );
        }
        Self {
            config: Arc::new(config),
        }
    }
}

impl<S> Layer<S> for CsrfLayer {
    type Service = CsrfService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CsrfService {
            inner,
            config: Arc::clone(&self.config),
        }
    }
}

/// Tower service enforcing CSRF verification.
#[derive(Debug, Clone)]
pub struct CsrfService<S> {
    inner: S,
    config: Arc<CsrfConfig>,
}

impl<S> Service<Request<Body>> for CsrfService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let config = Arc::clone(&self.config);
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let method = req.method();

            // Safe HTTP methods do not mutate state and are exempt from CSRF
            if matches!(
                *method,
                Method::GET | Method::HEAD | Method::OPTIONS | Method::TRACE
            ) {
                // Why: a binding conflict (tossed duplicate session cookie) must
                // never block or lock out a safe request; it only disables cookie
                // injection because there is no trustworthy binding to sign.
                let mut anon_cookie_to_inject = None;
                let session_binding = match derive_session_binding(&req) {
                    Ok(binding) => Some(binding),
                    Err(CsrfBindingError::AnonymousBindingMissing) => {
                        if config.auto_inject_cookie {
                            let token = new_anonymous_token();
                            anon_cookie_to_inject = Some(token.clone());
                            Some(format!("anon:{token}"))
                        } else {
                            None
                        }
                    }
                    // Why: a binding conflict must never block a safe request;
                    // it only disables cookie injection.
                    Err(CsrfBindingError::ConflictingAnonymousCookies) => None,
                };
                // If auto_inject_cookie is enabled, ensure the client has a valid cookie token
                let mut token_to_inject = None;
                if let (true, Some(binding)) = (config.auto_inject_cookie, session_binding) {
                    // Why: cap candidate CSRF cookies before HMAC verification on safe methods
                    // too, matching the mutating-method branch so a `GET` carrying thousands of
                    // forged CSRF cookies cannot trigger unbounded HMAC work.
                    let has_valid_cookie = req
                        .headers()
                        .get_all(COOKIE)
                        .iter()
                        .filter_map(|val| val.to_str().ok())
                        .flat_map(|cookies| cookies.split(';'))
                        .filter_map(|pair| {
                            let (name, value) = pair.trim().split_once('=')?;
                            (name == config.cookie_name).then_some(value)
                        })
                        .take(MAX_CSRF_COOKIE_CANDIDATES)
                        .any(|value| config.verify_token_for_session(value, &binding));

                    if !has_valid_cookie {
                        token_to_inject = Some(config.generate_token_for_session(&binding));
                    }
                }

                let mut res = inner.call(req).await?;
                if let Some(anon) = anon_cookie_to_inject {
                    let cookie_str = make_anonymous_cookie_header(&anon, &config);
                    if let Ok(val) = HeaderValue::from_str(&cookie_str) {
                        res.headers_mut().append(SET_COOKIE, val);
                    }
                }
                if let Some(tok) = token_to_inject {
                    let cookie_str = config.make_cookie_header(&tok);
                    if let Ok(val) = HeaderValue::from_str(&cookie_str) {
                        res.headers_mut().append(SET_COOKIE, val);
                    }
                }
                return Ok(res);
            }

            let path = req.uri().path();
            for exempt in &config.exempt_prefixes {
                let is_exempt = if exempt.ends_with('/') {
                    path.starts_with(exempt)
                } else {
                    path == exempt
                        || path
                            .strip_prefix(exempt)
                            .is_some_and(|rest| rest.starts_with('/'))
                };
                if is_exempt {
                    return inner.call(req).await;
                }
            }

            // Fail closed only for non-exempt, mutating requests.
            let session_binding = match derive_session_binding(&req) {
                Ok(binding) => binding,
                Err(CsrfBindingError::ConflictingAnonymousCookies) => {
                    let err = AppError::Public {
                        status: StatusCode::FORBIDDEN,
                        code: "CSRF_ANON_COOKIE_CONFLICT",
                        message: "Conflicting anonymous CSRF cookies; refusing binding".into(),
                    };
                    return Ok(err.into_response());
                }
                Err(CsrfBindingError::AnonymousBindingMissing) => {
                    let err = AppError::Public {
                        status: StatusCode::FORBIDDEN,
                        code: "CSRF_BINDING_MISSING",
                        message: "No verified identity or anonymous CSRF binding".into(),
                    };
                    return Ok(err.into_response());
                }
            };

            // Extract token from request header
            let Some(header_val) = req.headers().get(&config.header_name) else {
                let err = AppError::Public {
                    status: StatusCode::FORBIDDEN,
                    code: "CSRF_TOKEN_MISSING",
                    message: format!("Missing required CSRF header '{}'", config.header_name),
                };
                return Ok(err.into_response());
            };

            let Ok(header_token) = header_val.to_str() else {
                let err = AppError::Public {
                    status: StatusCode::FORBIDDEN,
                    code: "CSRF_TOKEN_INVALID",
                    message: "Malformed CSRF token header".into(),
                };
                return Ok(err.into_response());
            };

            // Extract matching tokens from Cookie headers, capped to prevent CPU/allocation
            // amplification from cookie-flooding attacks while tolerating subdomain cookie tossing.
            let mut matching_cookies = Vec::with_capacity(MAX_CSRF_COOKIE_CANDIDATES);
            'cookie_scan: for header_val in req.headers().get_all(COOKIE) {
                if let Ok(cookies) = header_val.to_str() {
                    for pair in cookies.split(';') {
                        if let Some((name, value)) = pair.trim().split_once('=')
                            && name == config.cookie_name
                        {
                            matching_cookies.push(value);
                            if matching_cookies.len() >= MAX_CSRF_COOKIE_CANDIDATES {
                                break 'cookie_scan;
                            }
                        }
                    }
                }
            }

            if matching_cookies.is_empty() {
                let err = AppError::Public {
                    status: StatusCode::FORBIDDEN,
                    code: "CSRF_TOKEN_MISSING",
                    message: format!("Missing required CSRF cookie '{}'", config.cookie_name),
                };
                return Ok(err.into_response());
            }

            // Why: verify `header_token` once with HMAC before comparing against cookie
            // candidates with `safe_equal`. Any cookie equal to a verified `header_token`
            // is guaranteed to carry the same valid signature, eliminating 2x per-cookie
            // HMAC recomputation (`RC-28`).
            if !config.verify_token_for_session(header_token, &session_binding) {
                let err = AppError::Public {
                    status: StatusCode::FORBIDDEN,
                    code: "CSRF_TOKEN_INVALID",
                    message: "CSRF token signature verification failed".into(),
                };
                return Ok(err.into_response());
            }

            let has_valid_match = matching_cookies
                .iter()
                .any(|&cookie_token| safe_equal(header_token.as_bytes(), cookie_token.as_bytes()));

            if !has_valid_match {
                let err = AppError::Public {
                    status: StatusCode::FORBIDDEN,
                    code: "CSRF_TOKEN_MISMATCH",
                    message: "CSRF token verification failed".into(),
                };
                return Ok(err.into_response());
            }

            inner.call(req).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_csrf_rejects_short_or_empty_secret() {
        assert_eq!(
            CsrfLayer::new(b"").unwrap_err(),
            CsrfConfigError::SecretTooShort { min: 32, actual: 0 }
        );
        assert_eq!(
            CsrfLayer::new(b"short-secret-only-25bytes").unwrap_err(),
            CsrfConfigError::SecretTooShort {
                min: 32,
                actual: 25,
            }
        );
        assert_eq!(
            CsrfConfig::base().with_secret(vec![0u8; 31]).unwrap_err(),
            CsrfConfigError::SecretTooShort {
                min: 32,
                actual: 31,
            }
        );
    }

    #[tokio::test]
    async fn test_csrf_with_random_secret_and_explicit_secret_sign_and_verify() {
        use tower::ServiceExt;

        let config = CsrfConfig::signed(b"high-entropy-shared-secret-key!!".to_vec()).unwrap();
        let token = config.generate_token();
        assert!(config.verify_token(&token));

        let dbg = format!("{config:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("high-entropy"));

        // Drive the layer instead of merely constructing it: a safe method
        // passes, a mutating one without the header is rejected, and a matching
        // header/cookie pair is accepted.
        let layer = CsrfLayer::with_random_secret();
        let header_name = layer.config.header_name.clone();
        let cookie_name = layer.config.cookie_name.clone();
        let anon_token = layer.config.generate_token_for_session("anon:browser");

        let inner = tower::service_fn(|_req: Request<Body>| async {
            Ok::<_, std::convert::Infallible>(Response::new(Body::empty()))
        });
        let mut service = layer.layer(inner);

        let get = Request::builder()
            .method(Method::GET)
            .uri("/")
            .body(Body::empty())
            .unwrap();
        let res = service.ready().await.unwrap().call(get).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let post = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(
                COOKIE,
                format!("__rume_csrf_anon=browser; {cookie_name}={anon_token}"),
            )
            .body(Body::empty())
            .unwrap();
        let res = service.ready().await.unwrap().call(post).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);

        let post = Request::builder()
            .method(Method::POST)
            .uri("/")
            .header(
                COOKIE,
                format!("__rume_csrf_anon=browser; {cookie_name}={anon_token}"),
            )
            .header(header_name, &anon_token)
            .body(Body::empty())
            .unwrap();
        let res = service.ready().await.unwrap().call(post).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[test]
    fn same_site_none_requires_secure() {
        let config = CsrfConfig::double_submit()
            .with_secure(false)
            .with_same_site(SameSitePolicy::None);
        assert!(config.cookie_secure);
        assert_eq!(config.cookie_same_site, SameSitePolicy::None);
        assert!(config.make_cookie_header("tok").contains("SameSite=None"));
        assert!(config.make_cookie_header("tok").contains("Secure"));

        // Lowering SameSite away from None may then disable Secure.
        let relaxed = config
            .with_same_site(SameSitePolicy::Lax)
            .with_secure(false);
        assert!(!relaxed.cookie_secure);
    }

    #[test]
    fn test_csrf_token_is_bound_to_session_and_expires() {
        let config = CsrfConfig::base()
            .with_secret(b"0123456789abcdef0123456789abcdef".to_vec())
            .unwrap()
            .with_token_ttl(Duration::from_secs(300));

        // Token bound to session A must be accepted for session A and rejected for session B / anon.
        let tok_a = config.generate_token_for_session("session-A");
        assert!(config.verify_token_for_session(&tok_a, "session-A"));
        assert!(!config.verify_token_for_session(&tok_a, "session-B"));
        assert!(!config.verify_token(&tok_a));

        // Expired token must be rejected.
        let issued_at = 1_700_000_000u64;
        let tok_timed = config.generate_token_at("session-A", issued_at);
        assert!(config.verify_token_at(&tok_timed, "session-A", issued_at + 300));
        assert!(!config.verify_token_at(&tok_timed, "session-A", issued_at + 301));
    }

    #[test]
    fn test_csrf_token_expiry_is_driven_by_the_injected_clock() {
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let config = CsrfConfig::base()
            .with_secret(b"0123456789abcdef0123456789abcdef".to_vec())
            .unwrap()
            .with_token_ttl(Duration::from_secs(300))
            .with_clock(clock.clone());

        let token = config.generate_token_for_session("session-A");
        assert!(config.verify_token_for_session(&token, "session-A"));

        clock.advance(Duration::from_secs(301));
        assert!(
            !config.verify_token_for_session(&token, "session-A"),
            "the injected clock must decide expiry"
        );
    }

    #[tokio::test]
    async fn test_csrf_service_rejects_cross_session_token_tossing() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        let token_for_a = config.generate_token_for_session("sid:sess-A-01");

        let app = Router::new()
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        // Same verified session -> 200 OK.
        let resp_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &token_for_a)
                    .header(COOKIE, format!("csrf_token={token_for_a}"))
                    .extension(Session::new(
                        rume_foundation::time::system_now_epoch_secs(),
                        "sess-A-01",
                        "user-A",
                        60,
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);

        // Victim session B with attacker's session-A token -> 403 Forbidden.
        let resp_cross_session = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &token_for_a)
                    .header(COOKIE, format!("csrf_token={token_for_a}"))
                    .extension(Session::new(
                        rume_foundation::time::system_now_epoch_secs(),
                        "sess-B-01",
                        "user-B",
                        60,
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_cross_session.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_csrf_binds_to_the_authenticated_identity_not_a_tossed_cookie() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        // The attacker's token is valid for the tossed cookie they control.
        let attacker_token = config.generate_token_for_session("tossed");

        let app = Router::new()
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        // The auth layer authenticated the victim; CSRF must bind to that
        // identity, not to the first (tossed) raw cookie.
        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &attacker_token)
                    .header(COOKIE, "rume_session=tossed; rume_session=victim-session")
                    .extension(AuthUser::new("victim"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_csrf_fails_closed_on_conflicting_duplicate_session_cookies() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        // An unauthenticated attacker can mint a token bound to the anonymous
        // context, so the anonymous fallback is not a safe binding.
        let anon_token = config.generate_token_for_session(ANON_BINDING_CONTEXT);

        let app = Router::new()
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        let resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &anon_token)
                    .header(
                        COOKIE,
                        format!(
                            "rume_session=victim; rume_session=tossed; csrf_token={anon_token}"
                        ),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "conflicting session cookies must never downgrade to the anonymous binding"
        );
    }

    #[tokio::test]
    async fn test_csrf_conflicting_cookies_do_not_block_safe_or_exempt_requests() {
        use axum::Router;
        use axum::routing::{get, post};
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let app = Router::new()
            .route("/safe", get(|| async { StatusCode::OK }))
            .route("/logout", post(|| async { StatusCode::OK }))
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::with_config(
                CsrfConfig::base()
                    .with_secret(secret)
                    .expect("secret")
                    .exempt("/logout"),
            ));
        let tossed = "rume_session=victim; rume_session=tossed";

        // A tossed cookie must not lock a user out of safe navigation...
        let safe = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/safe")
                    .header(COOKIE, tossed)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(safe.status(), StatusCode::OK);

        // ...or of an exempt route such as logout.
        let logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/logout")
                    .header(COOKIE, tossed)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout.status(), StatusCode::OK);

        // A non-exempt mutation still fails closed.
        let mutate = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header(COOKIE, tossed)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mutate.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_csrf_caps_matching_cookie_candidates() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        let valid_token = config.generate_token_for_session("anon:browser");

        let app = Router::new()
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        // 7 tossed cookies + 1 valid cookie (8th candidate, within cap) -> 200 OK
        let mut within_cap: Vec<String> = vec!["__rume_csrf_anon=browser".to_string()]
            .into_iter()
            .chain((0..7).map(|i| format!("csrf_token=tossed{i}.deadbeef")))
            .collect();
        within_cap.push(format!("csrf_token={valid_token}"));
        let resp_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &valid_token)
                    .header(COOKIE, within_cap.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);

        // 8 tossed cookies + 1 valid cookie (9th candidate, beyond cap) -> 403 Forbidden
        let mut beyond_cap: Vec<String> = vec!["__rume_csrf_anon=browser".to_string()]
            .into_iter()
            .chain((0..8).map(|i| format!("csrf_token=tossed{i}.deadbeef")))
            .collect();
        beyond_cap.push(format!("csrf_token={valid_token}"));
        let resp_denied = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &valid_token)
                    .header(COOKIE, beyond_cap.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_denied.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn optional_auth_unverified_cookie_cannot_forge_victim_csrf_token() {
        use tower::ServiceExt;

        let mut config = CsrfConfig::base()
            .with_secret(b"0123456789abcdef0123456789abcdef".to_vec())
            .unwrap();
        config.auto_inject_cookie = true;
        let checker = config.clone();
        let app = axum::Router::new()
            .route(
                "/read",
                axum::routing::get(|| async { "ok" }).post(|| async { "ok" }),
            )
            .layer(CsrfLayer::with_config(config));

        // Unverified, client-supplied session cookie equal to the victim's ID.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/read")
                    .header(COOKIE, "rume_session=victim")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let set_cookies: Vec<String> = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(str::to_string)
            .collect();
        let csrf = set_cookies
            .iter()
            .find_map(|c| c.strip_prefix("csrf_token="))
            .and_then(|rest| rest.split(';').next())
            .expect("csrf token injected")
            .to_string();
        let anon = set_cookies
            .iter()
            .find_map(|c| c.strip_prefix("__rume_csrf_anon="))
            .and_then(|rest| rest.split(';').next())
            .expect("anon binding injected")
            .to_string();
        assert!(
            !checker.verify_token_for_session(&csrf, "uid:victim"),
            "the token must not be bound to the unverified cookie value"
        );

        // Even presenting the token alongside a verified victim identity fails.
        let forged = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/read")
                    .header("x-csrf-token", &csrf)
                    .header(
                        COOKIE,
                        format!("__rume_csrf_anon={anon}; csrf_token={csrf}"),
                    )
                    .extension(AuthUser::new("victim"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forged.status(), StatusCode::FORBIDDEN);

        // The same token is valid for the anonymous browser it was minted for.
        let legit = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/read")
                    .header("x-csrf-token", &csrf)
                    .header(
                        COOKIE,
                        format!("__rume_csrf_anon={anon}; csrf_token={csrf}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(legit.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn user_id_literal_anon_cannot_use_anonymous_csrf_token() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        let anon_token = config.generate_token_for_session("anon:browser");
        let user_token = config.generate_token_for_session("uid:anon");

        let app = Router::new()
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        let request = |token: &str| {
            Request::builder()
                .method(Method::POST)
                .uri("/mutate")
                .header("x-csrf-token", token)
                .header(
                    COOKIE,
                    format!("__rume_csrf_anon=browser; csrf_token={token}"),
                )
                .extension(AuthUser::new("anon"))
                .body(Body::empty())
                .unwrap()
        };

        let denied = app.clone().oneshot(request(&anon_token)).await.unwrap();
        assert_eq!(
            denied.status(),
            StatusCode::FORBIDDEN,
            "a user literally named 'anon' must not share the anonymous namespace"
        );
        let allowed = app.oneshot(request(&user_token)).await.unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn session_id_rotation_invalidates_previous_csrf_token() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        let token = config.generate_token_for_session("sid:session-old");

        let app = Router::new()
            .route("/mutate", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        let rotated = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/mutate")
                    .header("x-csrf-token", &token)
                    .header(COOKIE, format!("csrf_token={token}"))
                    .extension(Session::new(
                        rume_foundation::time::system_now_epoch_secs(),
                        "session-new",
                        "user-1",
                        60,
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            rotated.status(),
            StatusCode::FORBIDDEN,
            "rotating the verified session id must invalidate the old token"
        );
    }

    #[tokio::test]
    async fn two_anonymous_browsers_cannot_share_csrf_token_login_csrf() {
        use axum::Router;
        use axum::routing::post;
        use tower::ServiceExt;

        let secret = b"0123456789abcdef0123456789abcdef".to_vec();
        let config = CsrfConfig::base().with_secret(secret.clone()).unwrap();
        let token = config.generate_token_for_session("anon:browser-1");

        let app = Router::new()
            .route("/login", post(|| async { StatusCode::OK }))
            .layer(CsrfLayer::new(secret).unwrap());

        let shared = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/login")
                    .header("x-csrf-token", &token)
                    .header(
                        COOKIE,
                        format!("__rume_csrf_anon=browser-2; csrf_token={token}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            shared.status(),
            StatusCode::FORBIDDEN,
            "an anonymous token is bound to one browser"
        );

        let own = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/login")
                    .header("x-csrf-token", &token)
                    .header(
                        COOKIE,
                        format!("__rume_csrf_anon=browser-1; csrf_token={token}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(own.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn safe_method_auto_inject_cookie_caps_csrf_cookie_candidates() {
        use tower::ServiceExt;

        let mut config = CsrfConfig::base()
            .with_secret(b"0123456789abcdef0123456789abcdef".to_vec())
            .unwrap();
        config.auto_inject_cookie = true;
        let valid_token = config.generate_token_for_session("anon:browser");

        let app = axum::Router::new()
            .route(
                "/read",
                axum::routing::get(|| async { "ok" }).post(|| async { "ok" }),
            )
            .layer(CsrfLayer::with_config(config));

        // 7 invalid CSRF cookies + 1 valid CSRF cookie (8th candidate, within cap) -> no Set-Cookie needed.
        let mut within_cap: Vec<String> = vec!["__rume_csrf_anon=browser".to_string()]
            .into_iter()
            .chain((0..7).map(|i| format!("csrf_token=tossed{i}.deadbeef")))
            .collect();
        within_cap.push(format!("csrf_token={valid_token}"));
        let resp_within = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/read")
                    .header(COOKIE, within_cap.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_within.status(), StatusCode::OK);
        assert!(
            resp_within.headers().get(SET_COOKIE).is_none(),
            "valid CSRF cookie within candidate cap must be recognized on GET"
        );

        // 8 invalid CSRF cookies + 1 valid CSRF cookie (9th candidate, beyond cap) -> stops at cap and injects fresh cookie.
        let mut beyond_cap: Vec<String> = vec!["__rume_csrf_anon=browser".to_string()]
            .into_iter()
            .chain((0..8).map(|i| format!("csrf_token=tossed{i}.deadbeef")))
            .collect();
        beyond_cap.push(format!("csrf_token={valid_token}"));
        let resp_beyond = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/read")
                    .header(COOKIE, beyond_cap.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_beyond.status(), StatusCode::OK);
        assert!(
            resp_beyond.headers().get(SET_COOKIE).is_some(),
            "GET must cap CSRF cookie verification at MAX_CSRF_COOKIE_CANDIDATES"
        );
    }

    fn any_method() -> impl proptest::prelude::Strategy<Value = Method> {
        use proptest::prelude::*;

        prop_oneof![
            Just(Method::GET),
            Just(Method::HEAD),
            Just(Method::OPTIONS),
            Just(Method::TRACE),
            Just(Method::POST),
            Just(Method::PUT),
            Just(Method::PATCH),
            Just(Method::DELETE),
            "[A-Z][A-Z0-9_-]{2,10}".prop_map(|token| {
                Method::from_bytes(token.as_bytes()).expect("valid method token")
            }),
        ]
    }

    proptest::proptest! {
        /// Without a CSRF token, exactly the methods RFC 9110 defines as safe pass.
        #[test]
        fn csrf_rejects_exactly_the_unsafe_methods_without_a_token(method in any_method()) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            runtime.block_on(async {
                use axum::Router;
                use axum::routing::any;
                use tower::ServiceExt;

                let app = Router::new()
                    .route("/mutate", any(|| async { StatusCode::OK }))
                    .layer(
                        CsrfLayer::new(b"0123456789abcdef0123456789abcdef")
                            .expect("valid secret"),
                    );
                let resp = app
                    .oneshot(
                        Request::builder()
                            .method(method.clone())
                            .uri("/mutate")
                            .body(Body::empty())
                            .expect("request"),
                    )
                    .await
                    .expect("service call");
                proptest::prop_assert_eq!(
                    resp.status() == StatusCode::OK,
                    method.is_safe(),
                    "method {} must be accepted exactly when it is safe",
                    method
                );
                Ok(())
            })?;
        }
    }
}
