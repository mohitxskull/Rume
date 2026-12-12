//! Ticket and session authentication/tenancy extractors for real-time endpoints.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::header::{AUTHORIZATION, COOKIE, ORIGIN};
use axum::http::request::Parts;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use rume_foundation::time::{Clock, SystemClock};
use rume_security::auth::{AuthUser, Session, SignedTokenClaims, TokenSigner};
use rume_security::tenant::Tenant;

use crate::broadcast::channel::Channel;
use crate::broadcast::registry::{BroadcastAuthContext, ChannelAuthorization, ChannelRegistry};
use crate::realtime::hub::{RealtimeError, RealtimeHub};

const REALTIME_TICKET_PURPOSE: &str = "realtime";

/// Header carrying the browser tab's socket ID on broadcast HTTP requests.
pub const SOCKET_ID_HEADER: &str = "x-socket-id";

/// Query parameter carrying the browser tab's socket ID on WebSocket/SSE upgrades.
pub const SOCKET_ID_QUERY_PARAM: &str = "socket_id";

/// Maximum accepted socket ID length in bytes.
pub const MAX_SOCKET_ID_LEN: usize = 128;

fn epoch_to_datetime(epoch_secs: u64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(i64::try_from(epoch_secs).ok()?, 0)
}

/// Origin of the identity attached to a real-time request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeAuthSource {
    /// A signed real-time ticket (query parameter or `Authorization: Bearer`).
    Ticket,
    /// An [`AuthUser`] inserted by upstream authentication middleware.
    AuthUser,
    /// A [`Session`] inserted by upstream authentication middleware.
    Session,
}

/// Verified claims extracted from a real-time ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeTicket {
    /// Authenticated user or subject ID.
    pub subject: String,
    /// Verified tenant ID bound to the ticket.
    pub tenant_id: String,
    /// Optional room restriction.
    pub room: Option<String>,
    /// Optional server-issued socket bound to the ticket.
    pub socket_id: Option<String>,
    /// Expiration timestamp (UNIX epoch seconds).
    pub expires_at: u64,
    /// Unique ticket nonce, used for optional single-use replay rejection.
    pub nonce: String,
}

/// Pluggable single-use tracking for ticket nonces.
///
/// Implementations return `Ok(true)` the first time a nonce is seen and
/// `Ok(false)` for a replay. Implementations must be safe to share across
/// connection tasks.
pub trait TicketNonceStore: std::fmt::Debug + Send + Sync {
    /// Atomically records `nonce` (expiring at `expires_at`) and reports
    /// whether it was previously unseen.
    fn consume(&self, nonce: &str, expires_at: u64) -> Result<bool, RealtimeError>;
}

/// Process-local [`TicketNonceStore`] backed by a mutex-guarded map.
///
/// Expired entries are pruned opportunistically on each `consume` call, so the
/// map is bounded by the number of unexpired tickets seen by this process.
#[derive(Debug)]
pub struct InMemoryTicketNonceStore {
    seen: Mutex<HashMap<String, u64>>,
    clock: Arc<dyn Clock>,
}

impl Default for InMemoryTicketNonceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryTicketNonceStore {
    /// Creates an empty nonce store.
    pub fn new() -> Self {
        Self {
            seen: Mutex::new(HashMap::new()),
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` to decide which nonces have expired.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl TicketNonceStore for InMemoryTicketNonceStore {
    fn consume(&self, nonce: &str, expires_at: u64) -> Result<bool, RealtimeError> {
        let now = self.clock.now().timestamp().max(0) as u64;
        let mut seen = self.seen.lock();
        seen.retain(|_, expires| *expires > now);
        match seen.entry(nonce.to_string()) {
            std::collections::hash_map::Entry::Occupied(_) => Ok(false),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(expires_at);
                Ok(true)
            }
        }
    }
}

/// HMAC-SHA256 signer and verifier for [`RealtimeTicket`]s.
#[derive(Debug, Clone)]
pub struct RealtimeTicketSigner {
    signer: TokenSigner,
    nonce_store: Option<Arc<dyn TicketNonceStore>>,
    clock: Arc<dyn Clock>,
}

impl RealtimeTicketSigner {
    /// Creates a new ticket signer (minimum 32-byte secret).
    ///
    /// No nonce store is attached by default: one ticket may legitimately open
    /// more than one transport (for example SSE followed by WebSocket). Call
    /// [`Self::with_in_memory_ticket_nonce_store`] to enforce single use.
    pub fn new(secret: impl AsRef<[u8]>) -> Result<Self, RealtimeError> {
        let signer =
            TokenSigner::new(secret).map_err(|e| RealtimeError::Unauthorized(e.to_string()))?;
        Ok(Self {
            signer,
            nonce_store: None,
            clock: Arc::new(SystemClock),
        })
    }

    /// Uses `clock` for ticket issuance and verification timestamps.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Adds a previous signing key so tickets signed before a rotation still verify.
    pub fn with_previous_key(mut self, key: impl AsRef<[u8]>) -> Result<Self, RealtimeError> {
        self.signer = self
            .signer
            .with_previous_key(key)
            .map_err(|e| RealtimeError::Unauthorized(e.to_string()))?;
        Ok(self)
    }

    /// Enables single-use ticket replay rejection with a custom [`TicketNonceStore`].
    pub fn with_ticket_nonce_store(mut self, store: Arc<dyn TicketNonceStore>) -> Self {
        self.nonce_store = Some(store);
        self
    }

    /// Enables single-use ticket replay rejection with an in-memory store.
    pub fn with_in_memory_ticket_nonce_store(self) -> Self {
        let clock = Arc::clone(&self.clock);
        self.with_ticket_nonce_store(Arc::new(InMemoryTicketNonceStore::new().with_clock(clock)))
    }

    /// Issues a signed ticket string for `(subject, tenant_id)` with optional room scope.
    pub fn issue(
        &self,
        subject: impl Into<String>,
        tenant_id: impl Into<String>,
        room: Option<String>,
        ttl_secs: u64,
    ) -> Result<String, RealtimeError> {
        self.issue_with_socket_id(subject, tenant_id, room, None, ttl_secs)
    }

    /// Issues a signed ticket that also binds a server-issued socket ID.
    ///
    /// Why: presence ownership must never be claimable by a raw client query
    /// parameter. Only a value the server generated at `/broadcasting/auth` and
    /// signed into this ticket may attach/release presence memberships.
    pub fn issue_with_socket_id(
        &self,
        subject: impl Into<String>,
        tenant_id: impl Into<String>,
        room: Option<String>,
        socket_id: Option<String>,
        ttl_secs: u64,
    ) -> Result<String, RealtimeError> {
        let tenant_id = tenant_id.into();
        RealtimeHub::validate_segment("tenant_id", &tenant_id)?;
        let now = self.clock.now().timestamp().max(0) as u64;
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert("tenant_id".to_string(), tenant_id);
        if let Some(r) = room {
            RealtimeHub::validate_segment("room", &r)?;
            metadata.insert("room".to_string(), r);
        }
        if let Some(socket_id) = socket_id {
            validate_socket_id(&socket_id)?;
            metadata.insert("socket_id".to_string(), socket_id);
        }

        let claims = SignedTokenClaims {
            purpose: REALTIME_TICKET_PURPOSE.to_string(),
            subject: subject.into(),
            expires_at: now.saturating_add(ttl_secs.max(1)),
            issued_at: now,
            nonce: rume_foundation::id::uuid_v4().to_string(),
            metadata,
        };
        self.signer
            .sign(&claims)
            .map_err(|e| RealtimeError::Unauthorized(e.to_string()))
    }

    /// Verifies a signed ticket string.
    ///
    /// When a [`TicketNonceStore`] is configured the ticket nonce is consumed
    /// here, so a replayed ticket is rejected with a 401.
    pub fn verify(&self, token: &str) -> Result<RealtimeTicket, RealtimeError> {
        let claims = self
            .signer
            .verify(
                token,
                REALTIME_TICKET_PURPOSE,
                self.clock.now().timestamp().max(0) as u64,
            )
            .map_err(|e| RealtimeError::Unauthorized(e.to_string()))?;
        if let Some(store) = &self.nonce_store
            && !store.consume(&claims.nonce, claims.expires_at)?
        {
            return Err(RealtimeError::Unauthorized(
                "realtime ticket already used".to_string(),
            ));
        }
        let tenant_id = claims
            .metadata
            .get("tenant_id")
            .filter(|s| !s.is_empty())
            .cloned()
            .ok_or_else(|| RealtimeError::Unauthorized("ticket missing tenant_id".to_string()))?;
        let room = claims.metadata.get("room").cloned();
        let socket_id = claims.metadata.get("socket_id").cloned();
        Ok(RealtimeTicket {
            subject: claims.subject,
            tenant_id,
            room,
            socket_id,
            expires_at: claims.expires_at,
            nonce: claims.nonce,
        })
    }
}

/// Computes the absolute instant at which a connection must close.
///
/// Combines the credential expiry with an optional hard connection TTL,
/// whichever comes first. Credential expiry is measured with the injectable
/// wall clock; the returned instant is on the `tokio` time driver.
pub(crate) fn expiry_deadline(
    expires_at: Option<DateTime<Utc>>,
    max_ttl: Option<Duration>,
    clock: &dyn Clock,
) -> Option<tokio::time::Instant> {
    let remaining = expires_at.map(|at| (at - clock.now()).to_std().unwrap_or(Duration::ZERO));
    let ttl = match (remaining, max_ttl) {
        (Some(remaining), Some(cap)) => Some(remaining.min(cap)),
        (Some(remaining), None) => Some(remaining),
        (None, Some(cap)) => Some(cap),
        (None, None) => None,
    };
    ttl.and_then(|ttl| tokio::time::Instant::now().checked_add(ttl))
}

/// Axum extractor authenticating a real-time WebSocket or SSE request and binding its `tenant_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeAuth {
    /// Authenticated subject ID.
    pub subject: String,
    /// Verified tenant ID (never trusted from client-supplied query/header params).
    pub tenant_id: String,
    /// Optional room restriction from a scoped ticket.
    pub room: Option<String>,
    /// Server-issued socket ID bound into a signed ticket, if any.
    pub socket_id: Option<String>,
    /// Absolute expiry of the ticket or session, when known.
    pub expires_at: Option<DateTime<Utc>>,
    /// Where this identity came from.
    pub source: RealtimeAuthSource,
}

impl RealtimeAuth {
    /// Verifies that the authenticated identity is permitted to join `room`.
    pub fn authorize_room(&self, room: &str) -> Result<(), RealtimeError> {
        if let Some(ref allowed) = self.room
            && allowed != room
        {
            return Err(RealtimeError::Forbidden(format!(
                "ticket scoped to room {allowed:?}, cannot access {room:?}"
            )));
        }
        Ok(())
    }
}

/// Returns `true` for channels that require explicit subscription authorization.
pub fn is_protected_room(room: &str) -> bool {
    room.starts_with("private-") || room.starts_with("presence-")
}

/// Rejects cross-site WebSocket/SSE upgrades that ride cookie-based identity.
///
/// Ticket and bearer-only requests are not origin-checked (they cannot be
/// replayed by a browser ambiently). Cookie/session requests fail closed when
/// `Origin` is missing, when it is not in `allowed_origins`, or when
/// `Sec-Fetch-Site: cross-site` is present.
pub fn enforce_cookie_origin(
    headers: &HeaderMap,
    auth: &RealtimeAuth,
    allowed_origins: &[String],
) -> Result<(), RealtimeError> {
    let sec_fetch_site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .map(str::trim);

    // Why: only ambient (cookie/session) identity is CSWSH-replayable. Ticket and
    // bearer credentials are not attached by the browser automatically.
    let cookie_based = auth.source == RealtimeAuthSource::Session
        || (auth.source == RealtimeAuthSource::AuthUser && headers.contains_key(COOKIE));
    if !cookie_based {
        return Ok(());
    }

    if sec_fetch_site.is_some_and(|site| site.eq_ignore_ascii_case("cross-site")) {
        return Err(RealtimeError::Forbidden(
            "cross-site realtime upgrade rejected".to_string(),
        ));
    }

    let origin = headers
        .get(ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|origin| !origin.is_empty());
    let Some(origin) = origin else {
        return Err(RealtimeError::Forbidden(
            "cookie-authenticated realtime upgrade requires an Origin header".to_string(),
        ));
    };
    let normalized = origin.trim_end_matches('/');
    let allowed = allowed_origins.iter().any(|candidate| {
        candidate
            .trim_end_matches('/')
            .eq_ignore_ascii_case(normalized)
    });
    if !allowed {
        return Err(RealtimeError::Forbidden(
            "origin is not allowed for cookie-authenticated realtime upgrades".to_string(),
        ));
    }
    Ok(())
}

/// Single choke-point authorizing a WebSocket/SSE room subscription.
///
/// Public rooms keep the existing tenant + optional ticket-room checks. For
/// `private-*` and `presence-*` rooms an unscoped identity is denied unless a
/// mounted [`ChannelRegistry`] approves it or the ticket itself is scoped to this
/// exact room. Fail closed: a missing registry is a denial, never a bypass.
pub async fn authorize_room_connection(
    auth: &RealtimeAuth,
    room: &str,
    registry: Option<&ChannelRegistry<BroadcastAuthContext>>,
) -> Result<(), RealtimeError> {
    auth.authorize_room(room)?;
    if !is_protected_room(room) {
        return Ok(());
    }
    if auth.room.as_deref() == Some(room) {
        return Ok(());
    }
    let Some(registry) = registry else {
        return Err(RealtimeError::Forbidden(format!(
            "room {room:?} requires a scoped ticket or channel registry approval"
        )));
    };
    let channel = Channel::parse_wire_name(room)
        .map_err(|_| RealtimeError::Forbidden(format!("invalid protected room {room:?}")))?;
    match registry
        .authorize(&channel, BroadcastAuthContext::from(auth.clone()))
        .await
    {
        Ok(ChannelAuthorization::Denied) => Err(RealtimeError::Forbidden(format!(
            "channel registry denied access to {room:?}"
        ))),
        Ok(_) => Ok(()),
        Err(_) => Err(RealtimeError::Forbidden(format!(
            "channel registry could not authorize {room:?}"
        ))),
    }
}

/// Browser-tab socket ID used only for delivery exclusion (`to_others`).
///
/// The ID is read from the [`SOCKET_ID_HEADER`] header or the
/// [`SOCKET_ID_QUERY_PARAM`] query parameter. It is client-supplied routing
/// metadata: it is validated and bounded, but never trusted for authorization.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocketId(pub Option<String>);

impl SocketId {
    /// Returns the socket ID when the client supplied one.
    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// Consumes the extractor, returning a generated ID when none was supplied.
    ///
    /// A generated ID can never match a `to_others` exclusion (the client does
    /// not know it), which keeps the default behavior "deliver everything".
    pub fn into_socket_id(self) -> String {
        self.0
            .unwrap_or_else(|| rume_foundation::id::uuid_v4().to_string())
    }
}

fn validate_socket_id(value: &str) -> Result<&str, RealtimeError> {
    if value.is_empty()
        || value.len() > MAX_SOCKET_ID_LEN
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        // Why: never echo the raw value back; it is client-controlled and may
        // contain control characters.
        return Err(RealtimeError::InvalidIdentifier {
            kind: "socket_id",
            value: value.chars().filter(|c| !c.is_control()).take(32).collect(),
        });
    }
    Ok(value)
}

impl<S: Send + Sync> FromRequestParts<S> for SocketId {
    type Rejection = RealtimeError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let from_header = parts
            .headers
            .get(SOCKET_ID_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let from_query = parts
            .uri
            .query()
            .and_then(|query| extract_query_param(query, SOCKET_ID_QUERY_PARAM));

        match from_header.or(from_query) {
            Some(value) => Ok(Self(Some(validate_socket_id(&value)?.to_string()))),
            None => Ok(Self(None)),
        }
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes `%XX` sequences, leaving malformed escapes untouched.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push(high * 16 + low);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_values(query: &str, key: &str) -> Vec<String> {
    query
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k) == key).then(|| percent_decode(v))
        })
        .collect()
}

fn extract_query_param(query: &str, key: &str) -> Option<String> {
    query_values(query, key)
        .into_iter()
        .find(|value| !value.is_empty())
}

fn strip_bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

fn check_cross_tenant_override(
    parts: &Parts,
    verified_tenant_id: &str,
) -> Result<(), RealtimeError> {
    if let Some(tenant) = parts.extensions.get::<Tenant>()
        && tenant.id != verified_tenant_id
    {
        return Err(RealtimeError::Forbidden(
            "tenant context does not match authenticated tenant".to_string(),
        ));
    }
    if let Some(query) = parts.uri.query()
        && let Some(client_tenant) = extract_query_param(query, "tenant_id")
        && client_tenant != verified_tenant_id
    {
        return Err(RealtimeError::Forbidden(
            "client-supplied tenant_id does not match authenticated tenant".to_string(),
        ));
    }
    Ok(())
}

impl<S: Send + Sync> FromRequestParts<S> for RealtimeAuth {
    type Rejection = RealtimeError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let query = parts.uri.query().unwrap_or("");
        if query_values(query, "ticket").len() > 1 {
            return Err(RealtimeError::InvalidRequest(
                "duplicate ticket query parameter".to_string(),
            ));
        }
        if query_values(query, "tenant_id").len() > 1 {
            return Err(RealtimeError::InvalidRequest(
                "duplicate tenant_id query parameter".to_string(),
            ));
        }

        let mut auth_headers = parts.headers.get_all(AUTHORIZATION).iter();
        let authorization = auth_headers.next();
        if auth_headers.next().is_some() {
            return Err(RealtimeError::Unauthorized(
                "multiple Authorization headers".to_string(),
            ));
        }
        let bearer_token = authorization
            .and_then(|v| v.to_str().ok())
            .and_then(strip_bearer);

        let query_token = extract_query_param(query, "ticket");

        if let Some(token) = bearer_token.or(query_token.as_deref()) {
            let signer = parts
                .extensions
                .get::<RealtimeTicketSigner>()
                .ok_or_else(|| {
                    RealtimeError::Unauthorized("realtime ticket signer not configured".to_string())
                })?;
            let ticket = signer.verify(token)?;
            check_cross_tenant_override(parts, &ticket.tenant_id)?;
            return Ok(Self {
                subject: ticket.subject,
                tenant_id: ticket.tenant_id,
                room: ticket.room,
                socket_id: ticket.socket_id,
                expires_at: epoch_to_datetime(ticket.expires_at),
                source: RealtimeAuthSource::Ticket,
            });
        }

        if let Some(user) = parts.extensions.get::<AuthUser>() {
            let tenant_id = user.tenant_id.clone().ok_or_else(|| {
                RealtimeError::Forbidden("authenticated user has no tenant_id".to_string())
            })?;
            check_cross_tenant_override(parts, &tenant_id)?;
            return Ok(Self {
                subject: user.id.clone(),
                tenant_id,
                room: None,
                socket_id: None,
                expires_at: None,
                source: RealtimeAuthSource::AuthUser,
            });
        }

        if let Some(session) = parts.extensions.get::<Session>() {
            // Why: `FromRequestParts` has no injectable clock; sessions were
            // already validated by the upstream session middleware, so this
            // explicit system-clock check is a last-line guard, never a
            // task-local fallback.
            if session.is_expired(&rume_foundation::time::SystemClock) {
                return Err(RealtimeError::Unauthorized("session expired".to_string()));
            }
            let tenant_id = session.tenant_id.clone().ok_or_else(|| {
                RealtimeError::Forbidden("authenticated session has no tenant_id".to_string())
            })?;
            check_cross_tenant_override(parts, &tenant_id)?;
            return Ok(Self {
                subject: session.user_id.clone(),
                tenant_id,
                room: None,
                socket_id: None,
                expires_at: epoch_to_datetime(session.effective_expires_at()),
                source: RealtimeAuthSource::Session,
            });
        }

        tracing::debug!(
            uri = %redact_ticket_query(&parts.uri.to_string()),
            "realtime authentication failed: missing ticket or session"
        );
        Err(RealtimeError::Unauthorized(
            "missing realtime ticket or authenticated session".to_string(),
        ))
    }
}

/// Redacts `?ticket=<value>` / `&ticket=<value>` query parameters from a URI string for safe logging.
pub fn redact_ticket_query(uri: &str) -> String {
    let Some((path, query)) = uri.split_once('?') else {
        return uri.to_string();
    };
    let redacted_pairs: Vec<String> = query
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map(|(k, _)| k).unwrap_or(pair);
            if key.eq_ignore_ascii_case("ticket") {
                "ticket=[REDACTED]".to_string()
            } else {
                pair.to_string()
            }
        })
        .collect();
    format!("{path}?{}", redacted_pairs.join("&"))
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn expiry_deadline_does_not_overflow_on_extreme_ttls() {
        assert!(expiry_deadline(None, Some(Duration::MAX), &SystemClock).is_none());
        assert!(expiry_deadline(None, Some(Duration::from_secs(30)), &SystemClock).is_some());
        assert!(expiry_deadline(None, None, &SystemClock).is_none());
    }
}
