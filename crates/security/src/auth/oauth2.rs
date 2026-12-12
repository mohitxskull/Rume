//! OAuth2 / OIDC authorization-code + PKCE (S256) and state/nonce helpers.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
#[cfg(feature = "http-client")]
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::RwLock;
use url::Url;

use crate::auth::error::AuthError;
use crate::auth::session::BoxFuture;

#[cfg(feature = "http-client")]
const MAX_DISCOVERY_RESPONSE_BYTES: usize = 1024 * 1024;
#[cfg(feature = "http-client")]
const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

fn random_b64_token() -> String {
    let mut bytes = [0u8; 32];
    rume_foundation::id::fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// RFC 7636 PKCE S256 challenge and verifier pair.
#[derive(Clone)]
pub struct PkceChallenge {
    /// Secret code verifier.
    pub code_verifier: SecretString,
    /// Base64url(SHA-256(code_verifier)) challenge.
    pub code_challenge: String,
}

impl std::fmt::Debug for PkceChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkceChallenge")
            .field("code_verifier", &"[REDACTED]")
            .field("code_challenge", &self.code_challenge)
            .finish()
    }
}

impl PkceChallenge {
    /// Generates a fresh 32-byte CSPRNG PKCE S256 challenge.
    pub fn generate() -> Self {
        let verifier = random_b64_token();
        let digest = Sha256::digest(verifier.as_bytes());
        let code_challenge = URL_SAFE_NO_PAD.encode(digest);
        Self {
            code_verifier: SecretString::from(verifier),
            code_challenge,
        }
    }

    /// Verifies a PKCE `verifier` against `challenge` using S256 in constant time.
    ///
    /// Rejects verifiers outside RFC 7636's `43..=128` length or its
    /// `[A-Za-z0-9-._~]` charset before hashing.
    pub fn verify_s256(verifier: &str, challenge: &str) -> bool {
        if !(43..=128).contains(&verifier.len())
            || !verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
            || challenge.is_empty()
        {
            return false;
        }
        let digest = Sha256::digest(verifier.as_bytes());
        let computed = URL_SAFE_NO_PAD.encode(digest);
        bool::from(computed.as_bytes().ct_eq(challenge.as_bytes()))
    }
}

/// OAuth2 / OIDC client configuration.
#[derive(Clone)]
pub struct OAuth2Config {
    /// Client identifier.
    pub client_id: String,
    /// Optional client secret.
    pub client_secret: Option<SecretString>,
    /// Authorization endpoint URL.
    pub authorization_endpoint: String,
    /// Token endpoint URL.
    pub token_endpoint: String,
    /// Redirect URI registered with the provider.
    pub redirect_uri: String,
    /// Requested scopes.
    pub scopes: Vec<String>,
    /// Expected OIDC issuer.
    pub issuer: Option<String>,
    /// Optional JWKS URI.
    pub jwks_uri: Option<String>,
}

impl std::fmt::Debug for OAuth2Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuth2Config")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .field("redirect_uri", &self.redirect_uri)
            .field("scopes", &self.scopes)
            .field("issuer", &self.issuer)
            .field("jwks_uri", &self.jwks_uri)
            .finish()
    }
}

/// OIDC Discovery document (`/.well-known/openid-configuration`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OidcDiscovery {
    /// Issuer identifier.
    pub issuer: String,
    /// Authorization endpoint URL.
    pub authorization_endpoint: String,
    /// Token endpoint URL.
    pub token_endpoint: String,
    /// JWKS URI.
    pub jwks_uri: String,
    /// Optional UserInfo endpoint URL.
    pub userinfo_endpoint: Option<String>,
    /// Optional end-session endpoint URL.
    pub end_session_endpoint: Option<String>,
    /// Supported response types.
    #[serde(default)]
    pub response_types_supported: Vec<String>,
    /// Supported PKCE code challenge methods.
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
}

impl OidcDiscovery {
    /// Parses an OIDC discovery JSON document.
    pub fn from_json(json: &str) -> Result<Self, AuthError> {
        serde_json::from_str(json).map_err(|e| {
            AuthError::InvalidCredentials(format!("invalid OIDC discovery document: {e}"))
        })
    }

    /// Converts this discovery document into [`OAuth2Config`], verifying `expected_issuer`
    /// and enforcing `https://` on all discovered endpoints.
    pub fn to_oauth2_config(
        &self,
        expected_issuer: &str,
        client_id: impl Into<String>,
        client_secret: Option<SecretString>,
        redirect_uri: impl Into<String>,
        scopes: Vec<String>,
    ) -> Result<OAuth2Config, AuthError> {
        self.to_oauth2_config_with_options(
            expected_issuer,
            client_id,
            client_secret,
            redirect_uri,
            scopes,
            false,
        )
    }

    /// Converts this discovery document into [`OAuth2Config`], verifying `expected_issuer`
    /// and validating discovered endpoints (`https://` required unless `allow_http` is `true`).
    pub fn to_oauth2_config_with_options(
        &self,
        expected_issuer: &str,
        client_id: impl Into<String>,
        client_secret: Option<SecretString>,
        redirect_uri: impl Into<String>,
        scopes: Vec<String>,
        allow_http: bool,
    ) -> Result<OAuth2Config, AuthError> {
        if self.issuer != expected_issuer {
            return Err(AuthError::InvalidCredentials(format!(
                "OIDC discovery issuer mismatch: expected '{expected_issuer}', got '{}'",
                self.issuer
            )));
        }

        validate_discovery_endpoint(
            "authorization_endpoint",
            &self.authorization_endpoint,
            allow_http,
        )?;
        validate_discovery_endpoint("token_endpoint", &self.token_endpoint, allow_http)?;
        validate_discovery_endpoint("jwks_uri", &self.jwks_uri, allow_http)?;
        if let Some(ref userinfo) = self.userinfo_endpoint {
            validate_discovery_endpoint("userinfo_endpoint", userinfo, allow_http)?;
        }
        if let Some(ref end_session) = self.end_session_endpoint {
            validate_discovery_endpoint("end_session_endpoint", end_session, allow_http)?;
        }

        Ok(OAuth2Config {
            client_id: client_id.into(),
            client_secret,
            authorization_endpoint: self.authorization_endpoint.clone(),
            token_endpoint: self.token_endpoint.clone(),
            redirect_uri: redirect_uri.into(),
            scopes,
            issuer: Some(self.issuer.clone()),
            jwks_uri: Some(self.jwks_uri.clone()),
        })
    }
}

fn validate_discovery_endpoint(field: &str, raw: &str, allow_http: bool) -> Result<(), AuthError> {
    let parsed = Url::parse(raw)
        .map_err(|e| AuthError::InvalidCredentials(format!("invalid OIDC {field} URL: {e}")))?;
    let Some(host) = parsed.host_str() else {
        return Err(AuthError::InvalidCredentials(format!(
            "OIDC {field} URL missing host"
        )));
    };
    if allow_http {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(AuthError::InvalidCredentials(format!(
                "OIDC {field} must use http or https"
            )));
        }
    } else {
        if parsed.scheme() != "https" {
            return Err(AuthError::InvalidCredentials(format!(
                "OIDC {field} must use HTTPS"
            )));
        }
        rume_foundation::ssrf::validate_host(host).map_err(|reason| {
            AuthError::InvalidCredentials(format!(
                "OIDC {field} blocked by SSRF protection: {reason}"
            ))
        })?;
    }
    Ok(())
}

/// Persisted OAuth2 authorization state for callback validation.
#[derive(Clone)]
pub struct OAuth2AuthState {
    /// CSRF state parameter.
    pub state: String,
    /// OIDC nonce parameter.
    pub nonce: String,
    /// PKCE code verifier.
    pub pkce_verifier: SecretString,
    /// Optional post-login redirect target.
    pub redirect_to: Option<String>,
    /// Browser/session binding captured when the flow started.
    pub session_binding: Option<String>,
    /// Expiration timestamp (UNIX epoch seconds).
    pub expires_at: u64,
}

impl std::fmt::Debug for OAuth2AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuth2AuthState")
            .field("state", &"[REDACTED]")
            .field("nonce", &"[REDACTED]")
            .field("pkce_verifier", &"[REDACTED]")
            .field("redirect_to", &self.redirect_to)
            .field("session_binding", &self.session_binding)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Async store for single-use OAuth2 authorization state.
pub trait OAuth2StateStore: Send + Sync + 'static {
    /// Saves an authorization state entry, pruning expired entries against `now_epoch_sec`.
    fn save(
        &self,
        state: OAuth2AuthState,
        now_epoch_sec: u64,
    ) -> BoxFuture<'_, Result<(), AuthError>>;

    /// Atomically consumes and removes the entry for `state`.
    fn consume<'a>(
        &'a self,
        state: &'a str,
    ) -> BoxFuture<'a, Result<Option<OAuth2AuthState>, AuthError>>;
}

#[derive(Debug, Default)]
struct InMemoryStateMap {
    entries: HashMap<String, OAuth2AuthState>,
    expiry_index: BTreeSet<(u64, String)>,
}

impl InMemoryStateMap {
    fn insert(&mut self, entry: OAuth2AuthState) {
        if let Some(prev) = self.entries.insert(entry.state.clone(), entry.clone()) {
            self.expiry_index.remove(&(prev.expires_at, prev.state));
        }
        self.expiry_index.insert((entry.expires_at, entry.state));
    }

    fn remove(&mut self, state: &str) -> Option<OAuth2AuthState> {
        let removed = self.entries.remove(state)?;
        self.expiry_index
            .remove(&(removed.expires_at, removed.state.clone()));
        Some(removed)
    }

    fn prune_expired(&mut self, now: u64) {
        while let Some((exp, _)) = self.expiry_index.first() {
            if *exp > now {
                break;
            }
            if let Some((_, state)) = self.expiry_index.pop_first()
                && self
                    .entries
                    .get(&state)
                    .is_some_and(|s| s.expires_at <= now)
            {
                self.entries.remove(&state);
            }
        }
    }
}

const DEFAULT_MAX_OAUTH2_STATE_ENTRIES: usize = 100_000;

/// Thread-safe in-memory [`OAuth2StateStore`].
#[derive(Debug, Clone)]
pub struct InMemoryOAuth2StateStore {
    inner: Arc<RwLock<InMemoryStateMap>>,
    max_entries: usize,
}

impl Default for InMemoryOAuth2StateStore {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(InMemoryStateMap::default())),
            max_entries: DEFAULT_MAX_OAUTH2_STATE_ENTRIES,
        }
    }
}

impl InMemoryOAuth2StateStore {
    /// Creates an empty in-memory OAuth2 state store with default capacity (100,000 entries).
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the maximum number of active entries retained before rejecting new saves.
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self
    }
}

impl OAuth2StateStore for InMemoryOAuth2StateStore {
    fn save(
        &self,
        state: OAuth2AuthState,
        now_epoch_sec: u64,
    ) -> BoxFuture<'_, Result<(), AuthError>> {
        Box::pin(async move {
            let mut map = self.inner.write().await;
            map.prune_expired(now_epoch_sec);
            if !map.entries.contains_key(&state.state) && map.entries.len() >= self.max_entries {
                return Err(AuthError::ProviderError(format!(
                    "OAuth2 state store capacity ({}) exceeded",
                    self.max_entries
                )));
            }
            map.insert(state);
            Ok(())
        })
    }

    fn consume<'a>(
        &'a self,
        state: &'a str,
    ) -> BoxFuture<'a, Result<Option<OAuth2AuthState>, AuthError>> {
        Box::pin(async move {
            let mut map = self.inner.write().await;
            Ok(map.remove(state))
        })
    }
}

/// OAuth2 / OIDC authorization URL builder and callback validator.
#[derive(Debug, Clone)]
pub struct OAuth2Client {
    config: OAuth2Config,
}

impl OAuth2Client {
    /// Creates a new [`OAuth2Client`].
    pub fn new(config: OAuth2Config) -> Self {
        Self { config }
    }

    /// Starts an authorization-code + PKCE flow and persists state.
    pub async fn begin_authorization<S: OAuth2StateStore>(
        &self,
        store: &S,
        ttl_secs: u64,
        now_epoch_sec: u64,
        redirect_to: Option<String>,
    ) -> Result<(Url, OAuth2AuthState), AuthError> {
        self.begin_authorization_with_binding(store, ttl_secs, now_epoch_sec, redirect_to, None)
            .await
    }

    /// Starts a flow bound to a browser session identifier.
    ///
    /// The binding is stored server-side and compared in constant time when the
    /// callback is consumed, so a state stolen by another browser is unusable.
    pub async fn begin_authorization_with_binding<S: OAuth2StateStore>(
        &self,
        store: &S,
        ttl_secs: u64,
        now_epoch_sec: u64,
        redirect_to: Option<String>,
        session_binding: Option<String>,
    ) -> Result<(Url, OAuth2AuthState), AuthError> {
        if let Some(ref target) = redirect_to {
            let valid = target.starts_with('/')
                && !target.starts_with("//")
                && !target.bytes().any(|b| b == b'\\' || b.is_ascii_control());
            if !valid {
                return Err(AuthError::InvalidCredentials(
                    "redirect_to must be a relative path starting with '/'".to_owned(),
                ));
            }
        }

        validate_discovery_endpoint(
            "authorization_endpoint",
            &self.config.authorization_endpoint,
            false,
        )?;
        validate_redirect_uri(&self.config.redirect_uri)?;

        let state = random_b64_token();
        let nonce = random_b64_token();
        let pkce = PkceChallenge::generate();

        let auth_state = OAuth2AuthState {
            state: state.clone(),
            nonce: nonce.clone(),
            pkce_verifier: pkce.code_verifier,
            redirect_to,
            session_binding,
            expires_at: now_epoch_sec.saturating_add(ttl_secs),
        };

        let mut url = Url::parse(&self.config.authorization_endpoint).map_err(|e| {
            AuthError::InvalidCredentials(format!("invalid authorization_endpoint: {e}"))
        })?;

        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("response_type", "code");
            pairs.append_pair("client_id", &self.config.client_id);
            pairs.append_pair("redirect_uri", &self.config.redirect_uri);
            if !self.config.scopes.is_empty() {
                pairs.append_pair("scope", &self.config.scopes.join(" "));
            }
            pairs.append_pair("state", &state);
            pairs.append_pair("nonce", &nonce);
            pairs.append_pair("code_challenge", &pkce.code_challenge);
            pairs.append_pair("code_challenge_method", "S256");
        }

        store.save(auth_state.clone(), now_epoch_sec).await?;
        Ok((url, auth_state))
    }

    /// Consumes a callback `state` and returns the pending exchange.
    ///
    /// Validates expiry, the RFC 9207 `iss` callback parameter (when the
    /// provider advertises an issuer), and the browser session binding in
    /// constant time. The returned value must be used: it carries the PKCE
    /// verifier and the nonce check.
    pub async fn consume_callback_state<S: OAuth2StateStore>(
        &self,
        store: &S,
        received_state: &str,
        callback_iss: Option<&str>,
        session_binding: &str,
        now_epoch_sec: u64,
    ) -> Result<PendingOAuth2Exchange, AuthError> {
        let Some(auth_state) = store.consume(received_state).await? else {
            return Err(AuthError::InvalidCredentials(
                "unknown or replayed OAuth2 state".to_owned(),
            ));
        };

        if now_epoch_sec >= auth_state.expires_at {
            return Err(AuthError::Expired);
        }

        if let Some(expected_issuer) = self.config.issuer.as_deref() {
            let Some(received_issuer) = callback_iss else {
                return Err(AuthError::InvalidCredentials(
                    "missing RFC 9207 iss callback parameter".to_owned(),
                ));
            };
            if !bool::from(received_issuer.as_bytes().ct_eq(expected_issuer.as_bytes())) {
                return Err(AuthError::InvalidCredentials(
                    "OAuth2 callback issuer mismatch".to_owned(),
                ));
            }
        }

        if let Some(expected_binding) = auth_state.session_binding.as_deref()
            && !bool::from(
                session_binding
                    .as_bytes()
                    .ct_eq(expected_binding.as_bytes()),
            )
        {
            return Err(AuthError::InvalidCredentials(
                "OAuth2 callback session binding mismatch".to_owned(),
            ));
        }

        let requires_nonce = self
            .config
            .scopes
            .iter()
            .flat_map(|s| s.split_whitespace())
            .any(|s| s == "openid");

        Ok(PendingOAuth2Exchange {
            nonce: auth_state.nonce,
            requires_nonce,
            pkce_verifier: auth_state.pkce_verifier,
            redirect_to: auth_state.redirect_to,
        })
    }
}

/// A callback state that has been consumed but not yet fully validated.
///
/// The ID-token nonce must be checked with [`Self::verify_id_token_nonce`]
/// before the authorization code is exchanged.
#[must_use = "the pending exchange must verify the ID-token nonce"]
pub struct PendingOAuth2Exchange {
    nonce: String,
    requires_nonce: bool,
    pkce_verifier: SecretString,
    redirect_to: Option<String>,
}

impl std::fmt::Debug for PendingOAuth2Exchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOAuth2Exchange")
            .field("nonce", &"[REDACTED]")
            .field("requires_nonce", &self.requires_nonce)
            .field("pkce_verifier", &"[REDACTED]")
            .field("redirect_to", &self.redirect_to)
            .finish()
    }
}

impl PendingOAuth2Exchange {
    /// The PKCE verifier to send with the token exchange.
    pub fn pkce_verifier(&self) -> &str {
        self.pkce_verifier.expose_secret()
    }

    /// Optional post-login redirect target.
    pub fn redirect_to(&self) -> Option<&str> {
        self.redirect_to.as_deref()
    }

    /// Verifies the ID-token `nonce` in constant time, consuming the exchange.
    pub fn verify_id_token_nonce(self, nonce: Option<&str>) -> Result<(), AuthError> {
        match nonce {
            Some(nonce) => {
                if !bool::from(nonce.as_bytes().ct_eq(self.nonce.as_bytes())) {
                    return Err(AuthError::InvalidCredentials(
                        "OAuth2 nonce mismatch".to_owned(),
                    ));
                }
            }
            // Why: OIDC flows (`openid` scope) issue an ID token bound to the
            // stored nonce; accepting `None` would bypass replay/mix-up
            // protection completely (`RC-04`).
            None if self.requires_nonce => {
                return Err(AuthError::InvalidCredentials(
                    "missing required OIDC nonce".to_owned(),
                ));
            }
            None => {}
        }
        Ok(())
    }
}

/// Rejects a `redirect_uri` that is not an absolute http(s) URL.
fn validate_redirect_uri(raw: &str) -> Result<(), AuthError> {
    let parsed = Url::parse(raw)
        .map_err(|e| AuthError::InvalidCredentials(format!("invalid redirect_uri: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AuthError::InvalidCredentials(
            "redirect_uri must use http or https".to_owned(),
        ));
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(AuthError::InvalidCredentials(
            "redirect_uri must not contain userinfo".to_owned(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(AuthError::InvalidCredentials(
            "redirect_uri missing host".to_owned(),
        ));
    }
    if parsed.scheme() == "http" {
        let host = parsed.host_str().unwrap_or_default();
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(false);
        if !loopback {
            return Err(AuthError::InvalidCredentials(
                "redirect_uri must use HTTPS outside loopback".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Reqwest-backed OIDC discovery client (enabled by feature `http-client`).
#[cfg(feature = "http-client")]
#[derive(Debug, Clone)]
pub struct ReqwestOidcDiscoveryClient {
    allow_http: bool,
}

#[cfg(feature = "http-client")]
impl ReqwestOidcDiscoveryClient {
    /// Creates a new [`ReqwestOidcDiscoveryClient`].
    pub fn new() -> Self {
        Self { allow_http: false }
    }

    /// Allows plain HTTP URLs for local tests only.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn allow_http_for_tests(mut self) -> Self {
        self.allow_http = true;
        self
    }

    /// Fetches and parses `/.well-known/openid-configuration` for `issuer`.
    pub async fn discover(&self, issuer: &str) -> Result<OidcDiscovery, AuthError> {
        let parsed_issuer = Url::parse(issuer)
            .map_err(|e| AuthError::InvalidCredentials(format!("invalid issuer URL: {e}")))?;
        if parsed_issuer.query().is_some()
            || parsed_issuer.fragment().is_some()
            || !parsed_issuer.username().is_empty()
            || parsed_issuer.password().is_some()
        {
            return Err(AuthError::InvalidCredentials(
                "OIDC issuer URL must not contain query, fragment, or userinfo".to_owned(),
            ));
        }
        crate::auth::ssrf::validate_outbound_url(
            &parsed_issuer,
            self.allow_http,
            "OIDC issuer URL",
        )?;

        let discovery_url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let parsed_discovery = Url::parse(&discovery_url).map_err(|e| {
            AuthError::InvalidCredentials(format!("invalid OIDC discovery URL: {e}"))
        })?;
        crate::auth::ssrf::validate_outbound_url(
            &parsed_discovery,
            self.allow_http,
            "OIDC discovery URL",
        )?;

        let client =
            crate::auth::ssrf::build_hardened_client(DEFAULT_DISCOVERY_TIMEOUT, self.allow_http)?;

        let resp =
            client.get(parsed_discovery).send().await.map_err(|e| {
                AuthError::ProviderError(format!("OIDC discovery fetch failed: {e}"))
            })?;
        if resp.status().is_redirection() {
            return Err(AuthError::ProviderError(format!(
                "OIDC discovery redirect rejected: HTTP {}",
                resp.status().as_u16()
            )));
        }
        let mut resp = resp
            .error_for_status()
            .map_err(|e| AuthError::ProviderError(format!("OIDC discovery HTTP error: {e}")))?;

        if let Some(len) = resp.content_length()
            && len > MAX_DISCOVERY_RESPONSE_BYTES as u64
        {
            return Err(AuthError::ProviderError(
                "OIDC discovery response exceeds maximum size".to_owned(),
            ));
        }

        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| AuthError::ProviderError(format!("OIDC discovery read failed: {e}")))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_DISCOVERY_RESPONSE_BYTES {
                return Err(AuthError::ProviderError(
                    "OIDC discovery response exceeds maximum size".to_owned(),
                ));
            }
            body.extend_from_slice(&chunk);
        }

        let text = std::str::from_utf8(&body).map_err(|e| {
            AuthError::ProviderError(format!("invalid UTF-8 in OIDC discovery: {e}"))
        })?;
        let doc = OidcDiscovery::from_json(text)?;
        if doc.issuer != issuer {
            return Err(AuthError::InvalidCredentials(format!(
                "OIDC discovery issuer mismatch: expected '{issuer}', got '{}'",
                doc.issuer
            )));
        }
        Ok(doc)
    }
}

#[cfg(feature = "http-client")]
impl Default for ReqwestOidcDiscoveryClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUER: Option<&str> = Some("https://idp.example.com");

    #[test]
    fn pkce_s256_challenge_matches_rfc7636_test_vector_and_verifies_constant_time() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected_challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(PkceChallenge::verify_s256(verifier, expected_challenge));
        assert!(!PkceChallenge::verify_s256(verifier, "wrong-challenge"));
        assert!(!PkceChallenge::verify_s256("", expected_challenge));

        let generated = PkceChallenge::generate();
        assert!(PkceChallenge::verify_s256(
            generated.code_verifier.expose_secret(),
            &generated.code_challenge
        ));

        // RFC 7636 §4.1: 43..=128 chars from [A-Za-z0-9-._~].
        let short = "a".repeat(42);
        let long = "a".repeat(129);
        let illegal = "a".repeat(42) + "+/";
        for bad in [short.as_str(), long.as_str(), illegal.as_str()] {
            assert!(!PkceChallenge::verify_s256(bad, expected_challenge));
        }
    }

    #[tokio::test]
    async fn oauth2_two_step_exchange_round_trip_binds_pkce_and_nonce() {
        let store = InMemoryOAuth2StateStore::new();
        let client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["openid".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });
        let now = rume_foundation::time::system_now_epoch_secs();

        let (_, state) = client
            .begin_authorization(&store, 300, now, Some("/dashboard".to_owned()))
            .await
            .unwrap();
        let debug = format!("{state:?}");
        assert!(!debug.contains(&state.state), "Debug must hide state");
        assert!(!debug.contains(state.pkce_verifier.expose_secret()));

        let pending = client
            .consume_callback_state(&store, &state.state, ISSUER, "", now + 10)
            .await
            .unwrap();
        assert_eq!(pending.redirect_to(), Some("/dashboard"));
        // Simulated token exchange uses the verifier, then the nonce is checked.
        assert_eq!(pending.pkce_verifier().len(), 43);
        assert!(pending.verify_id_token_nonce(Some(&state.nonce)).is_ok());

        let (_, state) = client
            .begin_authorization(&store, 300, now, None)
            .await
            .unwrap();
        let pending = client
            .consume_callback_state(&store, &state.state, ISSUER, "", now + 10)
            .await
            .unwrap();
        assert!(
            pending
                .verify_id_token_nonce(Some("mismatched-nonce"))
                .is_err()
        );
    }

    #[tokio::test]
    async fn oauth2_callback_rejects_issuer_mismatch_and_binding_mismatch() {
        let store = InMemoryOAuth2StateStore::new();
        let client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["profile".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });
        let now = rume_foundation::time::system_now_epoch_secs();

        let (_, state) = client
            .begin_authorization(&store, 300, now, None)
            .await
            .unwrap();
        assert!(
            client
                .consume_callback_state(
                    &store,
                    &state.state,
                    Some("https://evil.example"),
                    "",
                    now + 1
                )
                .await
                .is_err()
        );

        let (_, state) = client
            .begin_authorization_with_binding(&store, 300, now, None, Some("browser-a".into()))
            .await
            .unwrap();
        assert!(
            client
                .consume_callback_state(&store, &state.state, ISSUER, "browser-b", now + 1)
                .await
                .is_err(),
            "a state consumed by another browser must be rejected"
        );

        let (_, state) = client
            .begin_authorization_with_binding(&store, 300, now, None, Some("browser-a".into()))
            .await
            .unwrap();
        assert!(
            client
                .consume_callback_state(&store, &state.state, ISSUER, "browser-a", now + 1)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn oauth2_begin_authorization_and_single_use_callback_validation_rejects_replay_and_wrong_nonce()
     {
        let store = InMemoryOAuth2StateStore::new();
        let client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["openid".to_owned(), "profile".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });

        let now = rume_foundation::time::system_now_epoch_secs();
        let (url, auth_state) = client
            .begin_authorization(&store, 300, now, Some("/dashboard".to_owned()))
            .await
            .unwrap();

        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query.get("response_type").map(AsRef::as_ref), Some("code"));
        assert_eq!(query.get("client_id").map(AsRef::as_ref), Some("rume-web"));
        assert_eq!(
            query.get("code_challenge_method").map(AsRef::as_ref),
            Some("S256")
        );
        assert_eq!(
            query.get("state").map(AsRef::as_ref),
            Some(auth_state.state.as_str())
        );
        assert_eq!(
            query.get("nonce").map(AsRef::as_ref),
            Some(auth_state.nonce.as_str())
        );

        // Wrong nonce fails AND consumes state (single-use)
        let (url2, auth_state2) = client
            .begin_authorization(&store, 300, now, None)
            .await
            .unwrap();
        let _ = url2;
        assert!(matches!(
            client
                .consume_callback_state(&store, &auth_state2.state, ISSUER, "", now + 10)
                .await
                .and_then(|pending| pending.verify_id_token_nonce(Some("wrong-nonce"))),
            Err(AuthError::InvalidCredentials(_))
        ));
        assert!(matches!(
            client
                .consume_callback_state(&store, &auth_state2.state, ISSUER, "", now + 10)
                .await
                .and_then(|pending| pending.verify_id_token_nonce(Some(&auth_state2.nonce))),
            Err(AuthError::InvalidCredentials(_))
        ));

        // Valid callback succeeds once, replay fails
        let validated = client
            .consume_callback_state(&store, &auth_state.state, ISSUER, "", now + 10)
            .await
            .unwrap();
        validated
            .verify_id_token_nonce(Some(&auth_state.nonce))
            .expect("matching nonce");

        assert!(matches!(
            client
                .consume_callback_state(&store, &auth_state.state, ISSUER, "", now + 11)
                .await,
            Err(AuthError::InvalidCredentials(_))
        ));
    }

    #[tokio::test]
    async fn oauth2_callback_rejects_expired_state_and_still_consumes_it() {
        let store = InMemoryOAuth2StateStore::new();
        let client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["profile".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });

        let now = rume_foundation::time::system_now_epoch_secs();
        let (_, auth_state) = client
            .begin_authorization(&store, 60, now, None)
            .await
            .unwrap();

        // `expires_at` is exclusive: the exact deadline is already expired.
        assert!(matches!(
            client
                .consume_callback_state(&store, &auth_state.state, ISSUER, "", now + 60)
                .await,
            Err(AuthError::Expired)
        ));

        // Expiry must not leave the state replayable.
        assert!(matches!(
            client
                .consume_callback_state(&store, &auth_state.state, ISSUER, "", now + 1)
                .await,
            Err(AuthError::InvalidCredentials(_))
        ));
    }

    #[tokio::test]
    async fn oidc_validate_callback_rejects_missing_nonce_when_openid_scope_requested() {
        let store = InMemoryOAuth2StateStore::new();
        let oidc_client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["openid".to_owned(), "email".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });

        let now = rume_foundation::time::system_now_epoch_secs();
        let (_, oidc_state) = oidc_client
            .begin_authorization(&store, 300, now, None)
            .await
            .unwrap();

        let err = oidc_client
            .consume_callback_state(&store, &oidc_state.state, ISSUER, "", now + 10)
            .await
            .unwrap()
            .verify_id_token_nonce(None)
            .unwrap_err();
        assert!(
            matches!(err, AuthError::InvalidCredentials(ref msg) if msg == "missing required OIDC nonce"),
            "expected missing required OIDC nonce error, got {err:?}"
        );

        // Plain OAuth2 (without `openid` scope) may still omit `id_token_nonce`.
        let oauth2_client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-api".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["read:profile".to_owned()],
            issuer: None,
            jwks_uri: None,
        });
        let (_, oauth2_state) = oauth2_client
            .begin_authorization(&store, 300, now, None)
            .await
            .unwrap();
        assert!(
            oauth2_client
                .consume_callback_state(&store, &oauth2_state.state, None, "", now + 10)
                .await
                .is_ok()
        );

        // Space-delimited single scope string containing `openid` must also enforce nonce (`P2-10`).
        let space_delimited_oidc = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["openid profile email".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });
        let (_, space_state) = space_delimited_oidc
            .begin_authorization(&store, 300, now, None)
            .await
            .unwrap();
        let err = space_delimited_oidc
            .consume_callback_state(&store, &space_state.state, ISSUER, "", now + 10)
            .await
            .unwrap()
            .verify_id_token_nonce(None)
            .unwrap_err();
        assert!(
            matches!(err, AuthError::InvalidCredentials(ref msg) if msg == "missing required OIDC nonce"),
            "expected missing required OIDC nonce for space-delimited scope, got {err:?}"
        );
    }

    #[test]
    fn oidc_discovery_parses_document_and_rejects_issuer_mismatch() {
        let doc_json = r#"{
            "issuer": "https://idp.example.com",
            "authorization_endpoint": "https://idp.example.com/authorize",
            "token_endpoint": "https://idp.example.com/token",
            "jwks_uri": "https://idp.example.com/.well-known/jwks.json",
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"]
        }"#;

        let discovery = OidcDiscovery::from_json(doc_json).unwrap();
        let config = discovery
            .to_oauth2_config(
                "https://idp.example.com",
                "client-1",
                None,
                "https://app.example.com/cb",
                vec!["openid".to_owned()],
            )
            .unwrap();
        assert_eq!(config.token_endpoint, "https://idp.example.com/token");
        assert_eq!(
            config.jwks_uri.as_deref(),
            Some("https://idp.example.com/.well-known/jwks.json")
        );

        let mismatch = discovery.to_oauth2_config(
            "https://other-idp.example.com",
            "client-1",
            None,
            "https://app.example.com/cb",
            vec!["openid".to_owned()],
        );
        assert!(matches!(mismatch, Err(AuthError::InvalidCredentials(_))));
    }

    #[test]
    fn oidc_discovery_to_oauth2_config_rejects_non_https_endpoints() {
        let base = OidcDiscovery {
            issuer: "https://idp.example.com".to_owned(),
            authorization_endpoint: "https://idp.example.com/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/token".to_owned(),
            jwks_uri: "https://idp.example.com/.well-known/jwks.json".to_owned(),
            userinfo_endpoint: Some("https://idp.example.com/userinfo".to_owned()),
            end_session_endpoint: None,
            response_types_supported: vec![],
            code_challenge_methods_supported: vec![],
        };

        let mut bad_auth = base.clone();
        bad_auth.authorization_endpoint = "http://idp.example.com/authorize".to_owned();
        assert!(matches!(
            bad_auth.to_oauth2_config(
                "https://idp.example.com",
                "c",
                None,
                "https://app/cb",
                vec![]
            ),
            Err(AuthError::InvalidCredentials(_))
        ));

        let mut bad_token = base.clone();
        bad_token.token_endpoint = "http://idp.example.com/token".to_owned();
        assert!(matches!(
            bad_token.to_oauth2_config(
                "https://idp.example.com",
                "c",
                None,
                "https://app/cb",
                vec![]
            ),
            Err(AuthError::InvalidCredentials(_))
        ));

        let mut bad_jwks = base.clone();
        bad_jwks.jwks_uri = "http://idp.example.com/jwks.json".to_owned();
        assert!(matches!(
            bad_jwks.to_oauth2_config(
                "https://idp.example.com",
                "c",
                None,
                "https://app/cb",
                vec![]
            ),
            Err(AuthError::InvalidCredentials(_))
        ));

        let mut bad_userinfo = base.clone();
        bad_userinfo.userinfo_endpoint = Some("http://idp.example.com/userinfo".to_owned());
        assert!(matches!(
            bad_userinfo.to_oauth2_config(
                "https://idp.example.com",
                "c",
                None,
                "https://app/cb",
                vec![]
            ),
            Err(AuthError::InvalidCredentials(_))
        ));

        // Explicitly allowing HTTP permits HTTP endpoints for local tests.
        assert!(
            bad_userinfo
                .to_oauth2_config_with_options(
                    "https://idp.example.com",
                    "c",
                    None,
                    "https://app/cb",
                    vec![],
                    true
                )
                .is_ok()
        );
    }

    #[cfg(feature = "http-client")]
    #[tokio::test]
    async fn reqwest_oidc_discovery_rejects_ssrf_and_redirects() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let client = ReqwestOidcDiscoveryClient::new();
        for blocked in [
            "https://127.0.0.1",
            "https://169.254.169.254",
            "https://10.0.0.1",
            "https://[::1]",
            "https://localhost",
        ] {
            let err = client
                .discover(blocked)
                .await
                .expect_err(&format!("expected SSRF rejection for {blocked}"));
            assert!(matches!(err, AuthError::InvalidCredentials(_)));
        }

        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_clone = Arc::clone(&target_hits);
        let app = axum::Router::new()
            .route(
                "/.well-known/openid-configuration",
                axum::routing::get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/internal")],
                    )
                }),
            )
            .route(
                "/internal",
                axum::routing::get(move || {
                    let hits = Arc::clone(&target_hits_clone);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "{}"
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let test_client = ReqwestOidcDiscoveryClient::new().allow_http_for_tests();
        let err = test_client
            .discover(&format!("http://{addr}"))
            .await
            .expect_err("expected 302 redirect to be rejected");
        assert!(matches!(err, AuthError::ProviderError(ref msg) if msg.contains("redirect")));
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn in_memory_oauth2_state_store_enforces_max_entries_and_prunes_expired() {
        let store = InMemoryOAuth2StateStore::new().with_max_entries(2);
        let now = rume_foundation::time::system_now_epoch_secs();
        let make = |state: &str, expires_at: u64| OAuth2AuthState {
            state: state.to_owned(),
            nonce: "n".to_owned(),
            pkce_verifier: SecretString::from("v".to_owned()),
            redirect_to: None,
            session_binding: None,
            expires_at,
        };

        store.save(make("s1", now + 300), now).await.unwrap();
        store.save(make("s2", now + 300), now).await.unwrap();
        let err = store.save(make("s3", now + 300), now).await.unwrap_err();
        assert!(matches!(err, AuthError::ProviderError(ref m) if m.contains("capacity")));

        // Updating an existing key to expired and saving a new key prunes s1 and admits s3.
        store
            .save(make("s1", now.saturating_sub(1)), now)
            .await
            .unwrap();
        store.save(make("s3", now + 300), now).await.unwrap();
    }

    #[test]
    fn oidc_discovery_to_oauth2_config_rejects_ssrf_endpoints() {
        let doc = OidcDiscovery {
            issuer: "https://idp.example.com".to_owned(),
            authorization_endpoint: "https://idp.example.com/authorize".to_owned(),
            token_endpoint: "https://169.254.169.254/token".to_owned(),
            jwks_uri: "https://idp.example.com/.well-known/jwks.json".to_owned(),
            userinfo_endpoint: None,
            end_session_endpoint: None,
            response_types_supported: vec![],
            code_challenge_methods_supported: vec![],
        };

        let err = doc
            .to_oauth2_config(
                "https://idp.example.com",
                "client-1",
                None,
                "https://app.example.com/cb",
                vec!["openid".to_owned()],
            )
            .expect_err("metadata IP token_endpoint must be rejected");
        assert!(matches!(err, AuthError::InvalidCredentials(_)));
    }

    #[cfg(feature = "http-client")]
    #[tokio::test]
    async fn reqwest_oidc_discovery_rejects_query_fragment_userinfo_and_rfc6890_ssrf() {
        let client = ReqwestOidcDiscoveryClient::new();
        for invalid in [
            "https://issuer.example.com?x=1",
            "https://issuer.example.com#frag",
            "https://user:pass@issuer.example.com",
            "https://localhost./",
            "https://[64:ff9b::a9fe:a9fe]",
            "https://[::127.0.0.1]",
            "https://0.1.2.3",
            "https://198.18.0.1",
        ] {
            let err = client
                .discover(invalid)
                .await
                .expect_err(&format!("expected rejection for {invalid}"));
            assert!(
                matches!(err, AuthError::InvalidCredentials(_)),
                "unexpected error for {invalid}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn begin_authorization_rejects_unsafe_redirect_to_and_prunes_with_caller_clock() {
        let client = OAuth2Client::new(OAuth2Config {
            client_id: "rume-web".to_owned(),
            client_secret: None,
            authorization_endpoint: "https://idp.example.com/oauth2/authorize".to_owned(),
            token_endpoint: "https://idp.example.com/oauth2/token".to_owned(),
            redirect_uri: "https://app.example.com/callback".to_owned(),
            scopes: vec!["openid".to_owned()],
            issuer: Some("https://idp.example.com".to_owned()),
            jwks_uri: None,
        });
        let store = InMemoryOAuth2StateStore::new().with_max_entries(1);

        for bad in [
            "https://evil.example/phish",
            "//evil.example/phish",
            "/\\evil.example",
            "/ok\r\nSet-Cookie: a=b",
            "relative/no-leading-slash",
        ] {
            let err = client
                .begin_authorization(&store, 300, 1_000, Some(bad.to_owned()))
                .await
                .expect_err(&format!("expected redirect_to rejection for {bad:?}"));
            assert!(matches!(err, AuthError::InvalidCredentials(_)));
        }

        // Caller-supplied clock `1_000` must not be prematurely pruned by wall-clock time.
        let (_, s1) = client
            .begin_authorization(&store, 300, 1_000, Some("/dashboard".to_owned()))
            .await
            .unwrap();
        // Still live at t = 1_100 -> capacity 1 rejects a second state.
        let cap_err = client
            .begin_authorization(&store, 300, 1_100, None)
            .await
            .unwrap_err();
        assert!(matches!(cap_err, AuthError::ProviderError(_)));

        // At t = 1_301, s1 is expired against the caller's clock and pruned cleanly.
        let (_, s2) = client
            .begin_authorization(&store, 300, 1_301, None)
            .await
            .unwrap();
        assert_ne!(s1.state, s2.state);
        assert!(store.consume(&s1.state).await.unwrap().is_none());
        assert!(store.consume(&s2.state).await.unwrap().is_some());
    }
}
