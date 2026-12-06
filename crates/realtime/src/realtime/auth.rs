//! Ticket and session authentication/tenancy extractors for real-time endpoints.

use axum::extract::FromRequestParts;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use rume_security::auth::{AuthUser, Session, SignedTokenClaims, TokenSigner};
use rume_security::tenant::Tenant;
use std::collections::BTreeMap;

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

fn now_epoch_secs() -> u64 {
    rume_foundation::time::now().timestamp().max(0) as u64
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
}

/// HMAC-SHA256 signer and verifier for [`RealtimeTicket`]s.
#[derive(Debug, Clone)]
pub struct RealtimeTicketSigner {
    signer: TokenSigner,
}

impl RealtimeTicketSigner {
    /// Creates a new ticket signer (minimum 32-byte secret).
    pub fn new(secret: impl AsRef<[u8]>) -> Result<Self, RealtimeError> {
        let signer =
            TokenSigner::new(secret).map_err(|e| RealtimeError::Unauthorized(e.to_string()))?;
        Ok(Self { signer })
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
        let now = now_epoch_secs();
        let mut metadata = BTreeMap::new();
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
    pub fn verify(&self, token: &str) -> Result<RealtimeTicket, RealtimeError> {
        let claims = self
            .signer
            .verify(token, REALTIME_TICKET_PURPOSE, now_epoch_secs())
            .map_err(|e| RealtimeError::Unauthorized(e.to_string()))?;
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
        })
    }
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
            .filter(|value| !value.is_empty());
        let from_query = parts
            .uri
            .query()
            .and_then(|query| extract_query_param(query, SOCKET_ID_QUERY_PARAM));

        match from_header.or(from_query) {
            Some(value) => Ok(Self(Some(validate_socket_id(value)?.to_string()))),
            None => Ok(Self(None)),
        }
    }
}

fn extract_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key && !v.is_empty()).then_some(v)
    })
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
        let bearer_token = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                s.strip_prefix("Bearer ")
                    .or_else(|| s.strip_prefix("bearer "))
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let query_token = parts
            .uri
            .query()
            .and_then(|q| extract_query_param(q, "ticket"));

        if let Some(token) = bearer_token.or(query_token) {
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
            });
        }

        if let Some(session) = parts.extensions.get::<Session>() {
            if session.is_expired() {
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
            if let Some((k, _)) = pair.split_once('=')
                && k == "ticket"
            {
                "ticket=[REDACTED]".to_string()
            } else {
                pair.to_string()
            }
        })
        .collect();
    format!("{path}?{}", redacted_pairs.join("&"))
}
