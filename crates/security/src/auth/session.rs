//! Secure session management and storage contract.

use crate::auth::error::AuthError;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use sha2::{Digest, Sha256};
use std::sync::Arc;

use rume_foundation::time::{Clock, SystemClock};

/// Hashes a raw bearer session ID for storage and lookup.
///
/// Lowercase hex SHA-256: a database or Redis dump never contains a usable
/// cookie value.
pub fn hash_session_id(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Pinned boxed future type alias for async session store operations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Shortest caller-supplied session ID accepted by [`Session::new`].
///
/// Issued IDs are 43 characters (32 CSPRNG bytes, base64url); this floor only
/// rejects obviously low-entropy placeholders.
pub const MIN_SESSION_ID_LEN: usize = 8;

pub(crate) fn random_b64_token(len: usize) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut bytes = vec![0u8; len];
    rume_foundation::id::fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// An active authenticated user session.
///
/// Why: `tenant_id`, `roles`, `permissions`, and `data` carry `#[serde(default)]` because Redis
/// Lua's `cjson` library cannot distinguish empty JSON arrays `[]` from empty objects `{}` and
/// encodes empty Lua tables as `{}`; omitting empty optional collections in Lua during session
/// rotation while keeping `id`, `user_id`, and `expires_at` mandatory preserves structural JSON
/// round-tripping without string-hacking.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Session {
    /// Unique session identifier (e.g. cookie value).
    pub id: String,
    /// Associated user or subject identifier.
    pub user_id: String,
    /// Tenant this session is bound to (None for non-tenant sessions).
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Roles associated with this session.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Permissions associated with this session.
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Epoch timestamp when this session expires.
    pub expires_at: u64,
    /// Hard deadline that sliding expiry can never extend past.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absolute_expires_at: Option<u64>,
    /// Arbitrary session payload data.
    #[serde(default)]
    pub data: BTreeMap<String, String>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &"[REDACTED]")
            .field("user_id", &self.user_id)
            .field("tenant_id", &self.tenant_id)
            .field("roles", &self.roles)
            .field("permissions", &self.permissions)
            .field("expires_at", &self.expires_at)
            .field("absolute_expires_at", &self.absolute_expires_at)
            .field("data", &"[REDACTED]")
            .finish()
    }
}

impl Session {
    /// Creates a new session with an expiration duration from now.
    ///
    /// The ID must be at least [`MIN_SESSION_ID_LEN`] bytes. Prefer
    /// [`Self::issue`] for new sessions so the ID carries 256 bits of CSPRNG
    /// entropy.
    ///
    /// # Panics
    ///
    /// Panics when `id` is shorter than [`MIN_SESSION_ID_LEN`].
    pub fn new(
        now_epoch_sec: u64,
        id: impl Into<String>,
        user_id: impl Into<String>,
        ttl_secs: u64,
    ) -> Self {
        let id = id.into();
        assert!(
            id.len() >= MIN_SESSION_ID_LEN,
            "session ID must be at least {MIN_SESSION_ID_LEN} bytes"
        );
        Self {
            id,
            user_id: user_id.into(),
            tenant_id: None,
            roles: Vec::new(),
            permissions: Vec::new(),
            expires_at: now_epoch_sec.saturating_add(ttl_secs),
            absolute_expires_at: None,
            data: BTreeMap::new(),
        }
    }

    /// Issues a session with a fresh 256-bit base64url ID.
    pub fn issue(now_epoch_sec: u64, user_id: impl Into<String>, ttl_secs: u64) -> Self {
        Self::new(now_epoch_sec, random_b64_token(32), user_id, ttl_secs)
    }

    /// Sets a hard deadline that sliding expiry can never extend past.
    pub fn with_absolute_expiry(mut self, absolute_epoch_sec: u64) -> Self {
        self.absolute_expires_at = Some(absolute_epoch_sec);
        self.expires_at = self.expires_at.min(absolute_epoch_sec);
        self
    }

    /// Effective expiry: the earlier of the sliding and absolute deadlines.
    pub fn effective_expires_at(&self) -> u64 {
        match self.absolute_expires_at {
            Some(absolute) => self.expires_at.min(absolute),
            None => self.expires_at,
        }
    }

    /// Checks if this session has passed its expiration timestamp on `clock`.
    pub fn is_expired(&self, clock: &dyn Clock) -> bool {
        clock.now().timestamp().max(0) as u64 >= self.effective_expires_at()
    }

    /// Appends a role to this session.
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.roles.push(role.into());
        self
    }

    /// Appends a permission to this session.
    pub fn with_permission(mut self, permission: impl Into<String>) -> Self {
        self.permissions.push(permission.into());
        self
    }

    /// Binds this session to a tenant.
    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Inserts a key-value pair into arbitrary session data.
    pub fn with_data(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.data.insert(key.into(), value.into());
        self
    }
}

/// Interface for session persistence drivers.
pub trait SessionStore: Send + Sync + 'static {
    /// Loads a session by identifier. Returns `None` if absent or expired.
    fn load(&self, id: &str) -> BoxFuture<'_, Result<Option<Session>, AuthError>>;

    /// Saves or updates a session.
    fn save(&self, session: Session) -> BoxFuture<'_, Result<(), AuthError>>;

    /// Invalidates and removes a session.
    fn destroy(&self, id: &str) -> BoxFuture<'_, Result<(), AuthError>>;

    /// Atomically rotates a session identifier to prevent session fixation, copying existing data
    /// to the new ID and deleting the old ID.
    ///
    /// Why: required trait method (no default `load -> save -> destroy` body) because a
    /// non-atomic default permits logout resurrection (TOCTOU) and leaves pre-rotation IDs valid
    /// if `destroy` fails.
    fn regenerate_id<'a>(&'a self, old_id: &'a str) -> BoxFuture<'a, Result<Session, AuthError>>;

    /// Revokes every active session belonging to `user_id`.
    fn destroy_all_for_user(&self, user_id: &str) -> BoxFuture<'_, Result<u64, AuthError>>;

    /// Current epoch seconds used for sliding TTL policy.
    ///
    /// Defaults to the system clock; stores that own a clock override it.
    fn now_epoch_secs(&self) -> u64 {
        SystemClock.now().timestamp().max(0) as u64
    }

    /// Saves a session after applying sliding + absolute TTL policy.
    fn save_with_ttl(
        &self,
        mut session: Session,
        ttl: SessionTtlPolicy,
    ) -> BoxFuture<'_, Result<(), AuthError>>
    where
        Self: Sized,
    {
        let now = self.now_epoch_secs();
        session.expires_at = ttl.expiry_for(now, session.absolute_expires_at);
        self.save(session)
    }
}

/// Sliding (`idle`) plus optional absolute session lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTtlPolicy {
    /// Lifetime extended on activity.
    pub idle: u64,
    /// Hard cap from now, independent of activity.
    pub absolute: Option<u64>,
}

impl SessionTtlPolicy {
    /// Computes the effective expiry, never exceeding either deadline.
    pub fn expiry_for(&self, now: u64, stored_absolute: Option<u64>) -> u64 {
        let absolute = match (
            self.absolute.map(|a| now.saturating_add(a)),
            stored_absolute,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, b) => b,
        };
        let sliding = now.saturating_add(self.idle);
        match absolute {
            Some(absolute) => sliding.min(absolute),
            None => sliding,
        }
    }
}

/// Cookie attributes for the session ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCookieConfig {
    /// Cookie name (use `__Host-` only with `Path=/`, `Secure`, and no `Domain`).
    pub name: String,
    /// `Secure` attribute.
    pub secure: bool,
    /// `SameSite` value.
    pub same_site: &'static str,
    /// `Path` attribute.
    pub path: String,
    /// `HttpOnly` attribute.
    pub http_only: bool,
}

impl Default for SessionCookieConfig {
    fn default() -> Self {
        Self {
            name: "rume_session".to_string(),
            secure: true,
            same_site: "Lax",
            path: "/".to_string(),
            http_only: true,
        }
    }
}

impl SessionCookieConfig {
    /// Builds a `Set-Cookie` header for a raw session ID.
    pub fn build_set_cookie(
        &self,
        raw_id: &str,
        max_age: std::time::Duration,
    ) -> axum::http::HeaderValue {
        let mut cookie = format!(
            "{}={}; Max-Age={}; Path={}; SameSite={}",
            self.name,
            raw_id,
            max_age.as_secs(),
            self.path,
            self.same_site
        );
        if self.http_only {
            cookie.push_str("; HttpOnly");
        }
        if self.secure {
            cookie.push_str("; Secure");
        }
        axum::http::HeaderValue::from_str(&cookie).expect("cookie attributes are validated")
    }
}

#[derive(Debug, Default)]
struct InMemorySessionMap {
    sessions: std::collections::HashMap<String, Session>,
    /// Ordered `(expires_at, session_id)` index for O(k log N) expiry pruning.
    ///
    /// Why: scanning all live sessions on every `save`/`regenerate_id` is O(N)
    /// under the exclusive write lock; indexing by expiration lets mutations
    /// evict only already-expired entries in O(k log N) (O(1) when nothing is expired).
    expiry_index: std::collections::BTreeSet<(u64, String)>,
}

impl InMemorySessionMap {
    fn insert(&mut self, session: Session) {
        if let Some(prev) = self.sessions.insert(session.id.clone(), session.clone()) {
            self.expiry_index.remove(&(prev.expires_at, prev.id));
        }
        self.expiry_index.insert((session.expires_at, session.id));
    }

    fn remove(&mut self, id: &str) -> Option<Session> {
        let removed = self.sessions.remove(id)?;
        self.expiry_index
            .remove(&(removed.expires_at, removed.id.clone()));
        Some(removed)
    }

    fn prune_expired(&mut self, now: u64) {
        while let Some((exp, _)) = self.expiry_index.first() {
            if *exp > now {
                break;
            }
            if let Some((_, id)) = self.expiry_index.pop_first()
                && self.sessions.get(&id).is_some_and(|s| s.expires_at <= now)
            {
                self.sessions.remove(&id);
            }
        }
    }
}

const DEFAULT_MAX_SESSION_ENTRIES: usize = 100_000;

/// Thread-safe in-memory session store suitable for testing and single-instance deployments.
#[derive(Debug, Clone)]
pub struct InMemorySessionStore {
    inner: std::sync::Arc<tokio::sync::RwLock<InMemorySessionMap>>,
    max_entries: usize,
    clock: Arc<dyn Clock>,
}

impl Default for InMemorySessionStore {
    fn default() -> Self {
        Self {
            inner: std::sync::Arc::new(tokio::sync::RwLock::new(InMemorySessionMap::default())),
            max_entries: DEFAULT_MAX_SESSION_ENTRIES,
            clock: Arc::new(SystemClock),
        }
    }
}

impl InMemorySessionStore {
    /// Creates a new in-memory session store with default capacity (100,000 entries).
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures the maximum number of active sessions retained before rejecting new saves.
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries.max(1);
        self
    }

    /// Uses `clock` for session expiry and pruning.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl SessionStore for InMemorySessionStore {
    fn now_epoch_secs(&self) -> u64 {
        self.clock.now().timestamp().max(0) as u64
    }

    fn load(&self, id: &str) -> BoxFuture<'_, Result<Option<Session>, AuthError>> {
        let raw_id = id.to_string();
        let id = hash_session_id(id);
        Box::pin(async move {
            let expired = {
                let state = self.inner.read().await;
                if let Some(session) = state.sessions.get(&id) {
                    if session.is_expired(&*self.clock) {
                        true
                    } else {
                        let mut session = session.clone();
                        session.id = raw_id;
                        return Ok(Some(session));
                    }
                } else {
                    return Ok(None);
                }
            };
            if expired {
                let mut state = self.inner.write().await;
                if state
                    .sessions
                    .get(&id)
                    .is_some_and(|session| session.is_expired(&*self.clock))
                {
                    state.remove(&id);
                }
            }
            Ok(None)
        })
    }

    fn save(&self, session: Session) -> BoxFuture<'_, Result<(), AuthError>> {
        let raw_id = session.id.clone();
        let mut session = session;
        session.id = hash_session_id(&raw_id);
        Box::pin(async move {
            let now = self.clock.now().timestamp().max(0) as u64;
            let mut state = self.inner.write().await;
            state.prune_expired(now);
            if !state.sessions.contains_key(&session.id) && state.sessions.len() >= self.max_entries
            {
                return Err(AuthError::ProviderError(format!(
                    "in-memory session store capacity ({}) exceeded",
                    self.max_entries
                )));
            }
            state.insert(session);
            Ok(())
        })
    }

    fn destroy_all_for_user(&self, user_id: &str) -> BoxFuture<'_, Result<u64, AuthError>> {
        let user_id = user_id.to_string();
        Box::pin(async move {
            let mut state = self.inner.write().await;
            let ids: Vec<String> = state
                .sessions
                .iter()
                .filter(|(_, session)| session.user_id == user_id)
                .map(|(id, _)| id.clone())
                .collect();
            let removed = ids.len() as u64;
            for id in ids {
                state.remove(&id);
            }
            Ok(removed)
        })
    }

    fn destroy(&self, id: &str) -> BoxFuture<'_, Result<(), AuthError>> {
        let id = hash_session_id(id);
        Box::pin(async move {
            let mut state = self.inner.write().await;
            state.remove(&id);
            Ok(())
        })
    }

    /// Rotates a session identifier atomically: load → save → destroy all
    /// under a single write lock, so no interleaved destroy can resurrect
    /// the old id (session-fixation race).
    fn regenerate_id<'a>(&'a self, old_id: &'a str) -> BoxFuture<'a, Result<Session, AuthError>> {
        let old_id = hash_session_id(old_id);
        Box::pin(async move {
            let now = self.clock.now().timestamp().max(0) as u64;
            let mut state = self.inner.write().await;
            let Some(existing) = state.sessions.get(&old_id).cloned() else {
                return Err(AuthError::InvalidCredentials(
                    "cannot regenerate nonexistent session".into(),
                ));
            };

            if existing.is_expired(&*self.clock) {
                state.remove(&old_id);
                return Err(AuthError::InvalidCredentials(
                    "cannot regenerate expired session".into(),
                ));
            }

            state.prune_expired(now);

            let new_raw_id = random_b64_token(32);
            let new_session = Session {
                id: hash_session_id(&new_raw_id),
                user_id: existing.user_id,
                tenant_id: existing.tenant_id.clone(),
                roles: existing.roles,
                permissions: existing.permissions,
                data: existing.data,
                expires_at: existing.expires_at,
                absolute_expires_at: existing.absolute_expires_at,
            };
            state.insert(new_session.clone());
            state.remove(&old_id);
            Ok(Session {
                id: new_raw_id,
                ..new_session
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_expiry_is_driven_by_the_injected_clock() {
        let clock = rume_foundation::time::TestClock::frozen_at(rume_foundation::time::now());
        let now = clock.now().timestamp().max(0) as u64;
        let mut session = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            10,
        );
        session.expires_at = now + 10;

        assert!(!session.is_expired(&clock));
        clock.advance(std::time::Duration::from_secs(11));
        assert!(session.is_expired(&clock));
    }

    #[tokio::test]
    async fn in_memory_session_store_reads_the_injected_clock() {
        let clock = std::sync::Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let store = InMemorySessionStore::new().with_clock(clock.clone());
        let now = clock.now().timestamp().max(0) as u64;
        let mut session = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            10,
        );
        session.expires_at = now + 10;
        store.save(session).await.unwrap();

        assert!(store.load("sess-0001").await.unwrap().is_some());
        clock.advance(std::time::Duration::from_secs(11));
        assert!(
            store.load("sess-0001").await.unwrap().is_none(),
            "the injected clock must decide expiry"
        );
    }

    #[tokio::test]
    async fn save_with_ttl_applies_the_policy_from_the_store_clock() {
        let clock = std::sync::Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let store = InMemorySessionStore::new().with_clock(clock.clone());
        let now = clock.now().timestamp().max(0) as u64;
        let session = Session::new(now, "sess-0001", "u1", 10_000);

        store
            .save_with_ttl(
                session,
                SessionTtlPolicy {
                    idle: 60,
                    absolute: None,
                },
            )
            .await
            .unwrap();

        let loaded = store.load("sess-0001").await.unwrap().unwrap();
        assert_eq!(
            loaded.expires_at,
            now + 60,
            "sliding TTL must be computed from the store clock"
        );
    }

    #[tokio::test]
    async fn in_memory_session_store_evicts_expired_sessions() {
        let store = InMemorySessionStore::new();
        let mut expired = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "s-old-001",
            "u1",
            0,
        );
        expired.expires_at = 0;
        store.save(expired).await.unwrap();
        assert!(store.load("s-old-001").await.unwrap().is_none());
        let state = store.inner.read().await;
        assert_eq!(state.sessions.len(), 0);
        assert_eq!(state.expiry_index.len(), 0);
    }

    #[tokio::test]
    async fn concurrent_regenerate_id_has_exactly_one_winner() {
        use std::sync::Arc;

        let store = Arc::new(InMemorySessionStore::new());
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "s-old-001",
                "u1",
                3600,
            ))
            .await
            .unwrap();

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                store.regenerate_id("s-old-001").await
            }));
        }

        let (mut ok, mut err) = (0, 0);
        for task in tasks {
            match task.await.unwrap() {
                Ok(session) => {
                    ok += 1;
                    assert_ne!(session.id, "s-old-001");
                }
                Err(_) => err += 1,
            }
        }
        assert_eq!((ok, err), (1, 1), "exactly one regeneration may win");
        assert!(
            store.load("s-old-001").await.unwrap().is_none(),
            "the old session must be gone"
        );
    }

    #[test]
    fn session_debug_redacts_id_and_data() {
        let session = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            60,
        )
        .with_data("secret", "value");
        let debug = format!("{session:?}");
        assert!(!debug.contains("sess-0001"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(!debug.contains("value"), "{debug}");
        assert!(debug.contains("u1"));
    }

    #[test]
    fn absolute_ttl_caps_sliding_expiry() {
        let now = rume_foundation::time::system_now_epoch_secs();
        let session = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            300,
        )
        .with_absolute_expiry(now + 10);
        assert_eq!(session.effective_expires_at(), now + 10);

        let policy = SessionTtlPolicy {
            idle: 300,
            absolute: Some(1000),
        };
        assert_eq!(policy.expiry_for(now, Some(now + 5)), now + 5);
        assert_eq!(policy.expiry_for(now, None), now + 300);
    }

    #[tokio::test]
    async fn destroy_all_for_user_revokes_only_that_users_sessions() {
        let store = InMemorySessionStore::new();
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-a-01",
                "alice",
                300,
            ))
            .await
            .unwrap();
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-a-02",
                "alice",
                300,
            ))
            .await
            .unwrap();
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-b-01",
                "bob",
                300,
            ))
            .await
            .unwrap();

        assert_eq!(store.destroy_all_for_user("alice").await.unwrap(), 2);
        assert!(store.load("sess-a-01").await.unwrap().is_none());
        assert!(store.load("sess-a-02").await.unwrap().is_none());
        assert!(store.load("sess-b-01").await.unwrap().is_some());
    }

    #[test]
    fn issue_generates_unique_256_bit_base64url_ids() {
        let a = Session::issue(rume_foundation::time::system_now_epoch_secs(), "u1", 60);
        let b = Session::issue(rume_foundation::time::system_now_epoch_secs(), "u1", 60);
        assert_eq!(a.id.len(), 43, "32 bytes base64url without padding");
        assert_ne!(a.id, b.id);
        assert!(
            a.id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }

    #[tokio::test]
    async fn save_with_ttl_never_exceeds_absolute_deadline() {
        let store = InMemorySessionStore::new();
        let now = rume_foundation::time::system_now_epoch_secs();
        let session = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            10_000,
        )
        .with_absolute_expiry(now + 5);
        store
            .save_with_ttl(
                session,
                SessionTtlPolicy {
                    idle: 10_000,
                    absolute: Some(10_000),
                },
            )
            .await
            .unwrap();
        let loaded = store.load("sess-0001").await.unwrap().unwrap();
        assert!(loaded.expires_at <= now + 5);
        assert_eq!(loaded.effective_expires_at(), loaded.expires_at);
    }

    #[test]
    fn session_new_saturates_expiry_on_overflow() {
        let s = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            u64::MAX,
        );
        assert_eq!(s.expires_at, u64::MAX);
    }

    #[tokio::test]
    async fn in_memory_session_store_enforces_max_entries_and_prunes_expired() {
        let store = InMemorySessionStore::new().with_max_entries(2);
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-0001",
                "u1",
                300,
            ))
            .await
            .unwrap();
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-0002",
                "u2",
                300,
            ))
            .await
            .unwrap();

        let err = store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-0003",
                "u3",
                300,
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, AuthError::ProviderError(ref m) if m.contains("capacity")));

        // Mark s1 expired; next save prunes expired entries and admits s3.
        let mut expired_s1 = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-0001",
            "u1",
            0,
        );
        expired_s1.expires_at = 0;
        store.save(expired_s1).await.unwrap();
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-0003",
                "u3",
                300,
            ))
            .await
            .unwrap();
        assert!(store.load("sess-0003").await.unwrap().is_some());
    }
}
