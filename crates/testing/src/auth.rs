//! Authentication test helpers: JWT issuing, sessions, and API keys.

use std::sync::Arc;

use rume_foundation::time::Clock as _;
use rume_security::auth::api_key::ApiKeyStore;
use rume_security::auth::identity::AuthUser;
use rume_security::auth::jwt::{
    Es256TestKey, JwkSet, JwksFetcher, hs256_jwk_for_tests, sign_hs256_for_tests,
};
use rume_security::auth::session::{BoxFuture, Session, SessionStore};

/// An ephemeral HS256/ES256 JWT issuer with an in-process JWKS.
#[derive(Clone)]
pub struct TestJwtIssuer {
    key: IssuerKey,
    kid: String,
}

#[derive(Clone)]
enum IssuerKey {
    Hs256(Vec<u8>),
    Es256(Box<Es256TestKey>),
}

impl Default for TestJwtIssuer {
    fn default() -> Self {
        Self::hs256()
    }
}

impl TestJwtIssuer {
    /// Creates an issuer with a fresh random 256-bit HS256 secret.
    pub fn hs256() -> Self {
        let mut secret = vec![0u8; 32];
        rume_foundation::id::fill_bytes(&mut secret);
        Self {
            key: IssuerKey::Hs256(secret),
            kid: "rume-test-hs256".to_owned(),
        }
    }

    /// Creates an issuer with a fresh random ES256 (P-256) key.
    pub fn es256() -> Self {
        let kid = "rume-test-es256".to_owned();
        Self {
            key: IssuerKey::Es256(Box::new(Es256TestKey::generate(&kid))),
            kid,
        }
    }

    /// Sets the JWKS key id.
    pub fn with_kid(mut self, kid: impl Into<String>) -> Self {
        self.kid = kid.into();
        if matches!(self.key, IssuerKey::Es256(_)) {
            self.key = IssuerKey::Es256(Box::new(Es256TestKey::generate(&self.kid)));
        }
        self
    }

    /// Returns the public JWKS for verification.
    pub fn jwks(&self) -> JwkSet {
        let key = match &self.key {
            IssuerKey::Hs256(secret) => hs256_jwk_for_tests(secret, &self.kid),
            IssuerKey::Es256(key) => key.jwk(),
        };
        JwkSet { keys: vec![key] }
    }

    /// Returns an in-process [`JwksFetcher`] serving [`Self::jwks`].
    pub fn jwks_fetcher(&self) -> Arc<dyn JwksFetcher> {
        Arc::new(StaticJwksFetcher(self.jwks()))
    }

    /// Signs arbitrary claims.
    pub fn issue(&self, claims: serde_json::Value) -> String {
        match &self.key {
            IssuerKey::Hs256(secret) => sign_hs256_for_tests(secret, Some(&self.kid), &claims)
                .expect("HS256 test token should sign"),
            IssuerKey::Es256(key) => key.sign(&claims).expect("ES256 test token should sign"),
        }
    }

    /// Signs standard claims for `subject` (`sub`, `iat`, `exp`, `scope`).
    pub fn issue_for(&self, subject: &str, scopes: &[&str]) -> String {
        let now = rume_foundation::time::now().timestamp().max(0) as u64;
        self.issue(serde_json::json!({
            "sub": subject,
            "iat": now,
            "exp": now + 3600,
            "scope": scopes.join(" "),
        }))
    }
}

/// A JWKS fetcher serving a fixed key set.
#[derive(Debug, Clone)]
pub struct StaticJwksFetcher(pub JwkSet);

impl JwksFetcher for StaticJwksFetcher {
    fn fetch_jwks(&self) -> BoxFuture<'_, Result<JwkSet, rume_security::auth::AuthError>> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
}

/// Persists a session for `user` and returns the raw cookie value.
pub(crate) async fn session_cookie(
    store: &dyn SessionStore,
    user: &AuthUser,
    ttl_secs: u64,
) -> String {
    let now = rume_foundation::time::SystemClock.now().timestamp().max(0) as u64;
    let mut session = Session::issue(now, user.id.clone(), ttl_secs);
    session.tenant_id = user.tenant_id.clone();
    session.roles = user.roles.clone();
    session.permissions = user.permissions.clone();
    session.data = user.metadata.clone();
    let id = session.id.clone();
    store.save(session).await.expect("save test session");
    id
}

/// Issues an API key for `user` with `scopes` and returns its plaintext.
pub(crate) async fn api_key(store: &dyn ApiKeyStore, user: &AuthUser, scopes: &[&str]) -> String {
    use rume_foundation::error::ExposeSecret;

    let now = rume_foundation::time::now().timestamp().max(0) as u64;
    let issued = store
        .create(
            &user.id,
            user.tenant_id.as_deref(),
            "rume-test",
            scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            None,
            now,
        )
        .await
        .expect("issue test API key");
    issued.plaintext.expose_secret().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_security::auth::api_key::InMemoryApiKeyStore;
    use rume_security::auth::session::InMemorySessionStore;

    #[tokio::test]
    async fn jwt_issuer_serves_verifiable_jwks() {
        use rume_security::auth::jwt::{JwtAlgorithm, JwtValidationConfig, JwtVerifier};
        use std::time::Duration;

        let issuer = TestJwtIssuer::hs256();
        let token = issuer.issue_for("user-1", &["orders:read"]);
        assert_eq!(token.split('.').count(), 3);

        let mut config = JwtValidationConfig::default();
        config.allowed_algorithms.insert(JwtAlgorithm::Hs256);
        let verifier = JwtVerifier::from_jwks_fetcher(
            StaticJwksFetcher(issuer.jwks()),
            config,
            Duration::from_secs(60),
            Duration::from_secs(1),
        )
        .expect("verifier");
        let now = rume_foundation::time::now().timestamp().max(0) as u64;
        let claims = verifier.verify(&token, now).await.expect("verify token");
        assert_eq!(claims.sub.as_deref(), Some("user-1"));

        let jwks = issuer.jwks_fetcher().fetch_jwks().await.expect("jwks");
        assert_eq!(jwks.keys.len(), 1);
        assert_eq!(jwks.keys[0].kid.as_deref(), Some("rume-test-hs256"));
    }

    #[tokio::test]
    async fn es256_issuer_roundtrips_through_a_static_jwk_set() {
        use rume_security::auth::jwt::{JwtAlgorithm, JwtValidationConfig, JwtVerifier};

        let issuer = TestJwtIssuer::es256();
        let token = issuer.issue_for("user-2", &["orders:write"]);
        let mut config = JwtValidationConfig::default();
        config.allowed_algorithms.insert(JwtAlgorithm::Es256);
        let verifier = JwtVerifier::from_jwk_set(issuer.jwks(), config).expect("verifier");
        let now = rume_foundation::time::now().timestamp().max(0) as u64;
        let claims = verifier.verify(&token, now).await.expect("verify token");
        assert_eq!(claims.sub.as_deref(), Some("user-2"));
    }

    #[tokio::test]
    async fn session_and_api_key_helpers_use_the_real_stores() {
        let user = AuthUser::new("user-1").with_role("admin");
        let sessions = InMemorySessionStore::new();
        let cookie = session_cookie(&sessions, &user, 60).await;
        assert!(sessions.load(&cookie).await.expect("load").is_some());

        let keys = InMemoryApiKeyStore::new();
        let key = api_key(&keys, &user, &["orders:read"]).await;
        let record = keys.verify_key(&key, u64::MAX / 2).await.expect("verify");
        assert!(record.is_some());
    }
}
