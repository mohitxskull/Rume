//! `RealtimeHub`, configuration, room channels, and `PubSub` backplane.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use parking_lot::{Mutex, RwLock};
use rume_foundation::error::AppError;
use rume_messaging::pubsub::PubSub;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Notify, broadcast, watch};

/// Configuration for [`RealtimeHub`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeConfig {
    max_message_size: usize,
    max_frame_size: usize,
    max_write_buffer_size: usize,
    channel_capacity: usize,
    heartbeat_interval: Duration,
    heartbeat_timeout: Duration,
    shutdown_drain_timeout: Duration,
    sse_write_timeout: Duration,
    max_client_pings_per_interval: u32,
    max_connections_global: usize,
    max_connections_per_tenant: usize,
    max_rooms_per_tenant: usize,
    max_consecutive_lagged: usize,
    max_connection_ttl: Option<Duration>,
    allowed_origins: Vec<String>,
}

impl Default for RealtimeConfig {
    fn default() -> Self {
        Self {
            max_message_size: 64 * 1024,
            max_frame_size: 64 * 1024,
            max_write_buffer_size: 64 * 1024,
            channel_capacity: 256,
            heartbeat_interval: Duration::from_secs(30),
            heartbeat_timeout: Duration::from_secs(10),
            shutdown_drain_timeout: Duration::from_secs(5),
            sse_write_timeout: Duration::from_secs(30),
            max_client_pings_per_interval: 10,
            max_connections_global: 10_000,
            max_connections_per_tenant: 1_000,
            max_rooms_per_tenant: 1_000,
            max_consecutive_lagged: 3,
            max_connection_ttl: None,
            allowed_origins: Vec::new(),
        }
    }
}

impl RealtimeConfig {
    /// Maximum inbound WebSocket message size in bytes.
    pub fn max_message_size(&self) -> usize {
        self.max_message_size
    }

    /// Maximum inbound WebSocket frame size in bytes.
    pub fn max_frame_size(&self) -> usize {
        self.max_frame_size
    }

    /// Maximum outbound WebSocket write buffer in bytes.
    pub fn max_write_buffer_size(&self) -> usize {
        self.max_write_buffer_size
    }

    /// Per-room local broadcast channel capacity.
    pub fn channel_capacity(&self) -> usize {
        self.channel_capacity
    }

    /// Maximum time to wait for the next SSE chunk before emitting a keep-alive.
    pub fn sse_write_timeout(&self) -> Duration {
        self.sse_write_timeout
    }

    /// Maximum client Ping frames answered per heartbeat interval.
    pub fn max_client_pings_per_interval(&self) -> u32 {
        self.max_client_pings_per_interval
    }

    /// Maximum concurrent WebSocket/SSE connections across all tenants.
    pub fn max_connections_global(&self) -> usize {
        self.max_connections_global
    }

    /// Maximum concurrent WebSocket/SSE connections per tenant.
    pub fn max_connections_per_tenant(&self) -> usize {
        self.max_connections_per_tenant
    }

    /// Maximum concurrently subscribed rooms per tenant.
    pub fn max_rooms_per_tenant(&self) -> usize {
        self.max_rooms_per_tenant
    }

    /// Consecutive `Lagged` notifications tolerated before a subscriber is evicted.
    pub fn max_consecutive_lagged(&self) -> usize {
        self.max_consecutive_lagged
    }

    /// Hard cap on a single connection's lifetime, independent of ticket expiry.
    pub fn max_connection_ttl(&self) -> Option<Duration> {
        self.max_connection_ttl
    }

    /// Origins permitted for cookie-authenticated WebSocket/SSE upgrades.
    pub fn allowed_origins(&self) -> &[String] {
        &self.allowed_origins
    }

    /// Interval between server-initiated WebSocket Ping frames / SSE keep-alives.
    pub fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// Maximum time to wait for a WebSocket Pong before closing the client.
    pub fn heartbeat_timeout(&self) -> Duration {
        self.heartbeat_timeout
    }

    /// Maximum time `RealtimeHub::shutdown` waits for active connections to drain.
    pub fn shutdown_drain_timeout(&self) -> Duration {
        self.shutdown_drain_timeout
    }

    /// Returns an error when a field is zero and the hub could not run.
    pub fn validate(&self) -> Result<(), RealtimeError> {
        if self.channel_capacity == 0 {
            return Err(RealtimeError::Config(
                "channel_capacity must be non-zero".into(),
            ));
        }
        if self.max_message_size == 0 {
            return Err(RealtimeError::Config(
                "max_message_size must be non-zero".into(),
            ));
        }
        if self.max_frame_size == 0 {
            return Err(RealtimeError::Config(
                "max_frame_size must be non-zero".into(),
            ));
        }
        if self.max_write_buffer_size == 0 {
            return Err(RealtimeError::Config(
                "max_write_buffer_size must be non-zero".into(),
            ));
        }
        if self.max_connections_global == 0
            || self.max_connections_per_tenant == 0
            || self.max_rooms_per_tenant == 0
        {
            return Err(RealtimeError::Config(
                "connection and room limits must be non-zero".into(),
            ));
        }
        if self.max_consecutive_lagged == 0 {
            return Err(RealtimeError::Config(
                "max_consecutive_lagged must be non-zero".into(),
            ));
        }
        Ok(())
    }

    /// Clamps every field into the range the hub can serve.
    ///
    /// Fields are private and builders already clamp, so this is a defensive
    /// last line before `broadcast::channel` (which panics on zero capacity).
    fn normalized(mut self) -> Self {
        self.max_message_size = self.max_message_size.max(1);
        self.max_frame_size = self.max_frame_size.max(1);
        // Why 2: tungstenite requires `max_write_buffer_size > write_buffer_size`,
        // and the handler derives a write buffer of at least 1.
        self.max_write_buffer_size = self.max_write_buffer_size.max(2);
        self.channel_capacity = self.channel_capacity.max(1);
        self.max_connections_global = self.max_connections_global.max(1);
        self.max_connections_per_tenant = self.max_connections_per_tenant.max(1);
        self.max_rooms_per_tenant = self.max_rooms_per_tenant.max(1);
        self.max_consecutive_lagged = self.max_consecutive_lagged.max(1);
        self.max_client_pings_per_interval = self.max_client_pings_per_interval.max(1);
        self.sse_write_timeout = self.sse_write_timeout.max(Duration::from_millis(1));
        self.allowed_origins = self
            .allowed_origins
            .into_iter()
            .map(|origin| origin.trim().trim_end_matches('/').to_string())
            .filter(|origin| !origin.is_empty())
            .collect();
        // Why: `tokio::time::interval` panics on a zero period.
        self.heartbeat_interval = self.heartbeat_interval.max(Duration::from_millis(1));
        self
    }

    /// Sets the maximum inbound WebSocket frame size in bytes.
    pub fn with_max_frame_size(mut self, bytes: usize) -> Self {
        self.max_frame_size = bytes.max(1);
        self
    }

    /// Sets the maximum outbound WebSocket write buffer in bytes.
    pub fn with_max_write_buffer_size(mut self, bytes: usize) -> Self {
        self.max_write_buffer_size = bytes.max(1);
        self
    }

    /// Sets the per-chunk SSE timeout before a keep-alive comment is emitted.
    pub fn with_sse_write_timeout(mut self, timeout: Duration) -> Self {
        self.sse_write_timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Sets the maximum client Ping frames answered per heartbeat interval.
    pub fn with_max_client_pings_per_interval(mut self, limit: u32) -> Self {
        self.max_client_pings_per_interval = limit.max(1);
        self
    }

    /// Sets the global connection cap.
    pub fn with_max_connections_global(mut self, limit: usize) -> Self {
        self.max_connections_global = limit.max(1);
        self
    }

    /// Sets the per-tenant connection cap.
    pub fn with_max_connections_per_tenant(mut self, limit: usize) -> Self {
        self.max_connections_per_tenant = limit.max(1);
        self
    }

    /// Sets the per-tenant room cap.
    pub fn with_max_rooms_per_tenant(mut self, limit: usize) -> Self {
        self.max_rooms_per_tenant = limit.max(1);
        self
    }

    /// Sets how many consecutive `Lagged` notifications evict a subscriber.
    pub fn with_max_consecutive_lagged(mut self, limit: usize) -> Self {
        self.max_consecutive_lagged = limit.max(1);
        self
    }

    /// Caps a connection's lifetime independently of ticket expiry.
    pub fn with_max_connection_ttl(mut self, ttl: Duration) -> Self {
        self.max_connection_ttl = Some(ttl);
        self
    }

    /// Sets the origins allowed for cookie-authenticated upgrades.
    ///
    /// An empty list fails closed: cookie/session upgrades are rejected until
    /// at least one origin is configured.
    pub fn with_allowed_origins<I, S>(mut self, origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_origins = origins.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the maximum inbound WebSocket message size in bytes.
    pub fn with_max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes.max(1);
        self
    }

    /// Sets the per-room local broadcast channel capacity.
    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = capacity.max(1);
        self
    }

    /// Sets the heartbeat ping / keep-alive interval.
    ///
    /// Clamped to at least 1ms: `tokio::time::interval` panics on a zero period.
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval.max(Duration::from_millis(1));
        self
    }

    /// Sets the WebSocket Pong timeout.
    pub fn with_heartbeat_timeout(mut self, timeout: Duration) -> Self {
        self.heartbeat_timeout = timeout;
        self
    }

    /// Sets the graceful shutdown drain timeout.
    pub fn with_shutdown_drain_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_drain_timeout = timeout;
        self
    }
}

/// Event broadcast over [`RealtimeHub`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealtimeEvent {
    /// Event name (mapped to SSE `event:` and JSON `"event"`).
    pub event: String,
    /// JSON payload.
    pub data: serde_json::Value,
    /// Optional event ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional socket ID this event must not be delivered to.
    ///
    /// This is delivery routing metadata only: it is never used for
    /// authorization. WebSocket and SSE connections compare it with their own
    /// socket ID and skip matching events. Never serialized to clients: the
    /// exclusion target is server-side routing state, not wire data.
    #[serde(default, skip_serializing)]
    pub socket_id: Option<String>,
}

impl RealtimeEvent {
    /// Creates a new [`RealtimeEvent`] with the given event name and JSON payload.
    pub fn new(event: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            event: event.into(),
            data,
            id: None,
            socket_id: None,
        }
    }

    /// Attaches an event ID.
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Excludes the connection identified by `socket_id` from delivery.
    ///
    /// Exclusion is best-effort delivery routing, never an authorization
    /// shortcut: every other subscriber still receives the event.
    pub fn except_socket(mut self, socket_id: impl Into<String>) -> Self {
        self.socket_id = Some(socket_id.into());
        self
    }

    /// Returns `true` when this event must be skipped by `socket_id`.
    pub fn is_excluded_for(&self, socket_id: &str) -> bool {
        self.socket_id.as_deref() == Some(socket_id)
    }

    /// Rejects event names/IDs that would corrupt the SSE wire format.
    ///
    /// `\r`, `\n`, and `\0` are forbidden because they can terminate or inject
    /// SSE `event:`/`id:` lines.
    pub fn validate(&self) -> Result<(), RealtimeError> {
        validate_wire_field("event", &self.event)?;
        if let Some(id) = &self.id {
            validate_wire_field("event_id", id)?;
        }
        Ok(())
    }
}

fn validate_wire_field(kind: &'static str, value: &str) -> Result<(), RealtimeError> {
    if value.contains(['\r', '\n', '\0']) {
        // Why: sanitize before echoing; the raw value contains control characters
        // that could corrupt logs or the SSE wire.
        let sanitized: String = value
            .chars()
            .map(|c| if c.is_control() { '?' } else { c })
            .take(64)
            .collect();
        return Err(RealtimeError::InvalidIdentifier {
            kind,
            value: sanitized,
        });
    }
    Ok(())
}

/// Server-to-connection control signals broadcast by [`RealtimeHub`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeControl {
    /// Close every connection belonging to `(tenant_id, subject)`.
    DisconnectSubject {
        /// Tenant that owns the subject.
        tenant_id: String,
        /// Subject whose connections must close.
        subject: String,
    },
}

/// Errors returned by [`RealtimeHub`], auth extractors, and handlers.
#[derive(Debug, Error)]
pub enum RealtimeError {
    /// Invalid tenant or room identifier (e.g. empty or containing `:`).
    #[error("invalid {kind} identifier: {value:?}")]
    InvalidIdentifier {
        /// Identifier kind (`tenant_id` or `room`).
        kind: &'static str,
        /// Rejected value.
        value: String,
    },
    /// Backplane pub/sub error.
    #[error("realtime pubsub error: {0}")]
    PubSub(String),
    /// Hub is shutting down.
    #[error("realtime hub is shutting down")]
    ShuttingDown,
    /// Missing or invalid authentication credentials.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// Authenticated subject is not permitted to access the requested tenant or room.
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Invalid hub configuration.
    #[error("invalid realtime configuration: {0}")]
    Config(String),
    /// Malformed client request (for example duplicate query parameters).
    #[error("invalid realtime request: {0}")]
    InvalidRequest(String),
    /// A configured connection, room, or subscription limit was exceeded.
    #[error("realtime limit exceeded: {0}")]
    LimitExceeded(String),
}

impl IntoResponse for RealtimeError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidIdentifier { .. } => {
                (StatusCode::BAD_REQUEST, self.to_string()).into_response()
            }
            Self::PubSub(msg) => {
                // Why: log raw broker/TLS diagnostics server-side only and return an opaque
                // RFC 9457 error so internal hosts/credentials never leak even in dev mode.
                tracing::error!(error = %msg, "realtime pubsub error");
                AppError::internal("realtime pubsub error").into_response()
            }
            Self::ShuttingDown => {
                (StatusCode::SERVICE_UNAVAILABLE, self.to_string()).into_response()
            }
            Self::Unauthorized(_) => AppError::Unauthorized.into_response(),
            Self::Forbidden(_) => AppError::Forbidden.into_response(),
            Self::Config(msg) => {
                tracing::error!(error = %msg, "invalid realtime configuration");
                AppError::internal("invalid realtime configuration").into_response()
            }
            Self::InvalidRequest(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
            Self::LimitExceeded(msg) => (StatusCode::TOO_MANY_REQUESTS, msg).into_response(),
        }
    }
}

/// Result of receiving from a [`RealtimeSubscription`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RealtimeRecv {
    /// A broadcast event.
    Event(RealtimeEvent),
    /// The subscriber lagged behind by `u64` messages.
    Lagged(u64),
    /// The hub is shutting down gracefully.
    Shutdown,
    /// The underlying broadcast channel closed.
    Closed,
}

/// Counts consecutive `Lagged` notifications so a slow subscriber can be evicted.
#[derive(Debug, Clone)]
pub(crate) struct LagTracker {
    consecutive: usize,
    limit: usize,
}

impl LagTracker {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            consecutive: 0,
            limit: limit.max(1),
        }
    }

    /// Records a receive outcome and returns `true` when the subscriber must be evicted.
    pub(crate) fn record(&mut self, recv: &RealtimeRecv) -> bool {
        match recv {
            RealtimeRecv::Lagged(_) => {
                self.consecutive += 1;
                self.consecutive >= self.limit
            }
            _ => {
                self.consecutive = 0;
                false
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PubSubEnvelope {
    origin_node_id: String,
    event: RealtimeEvent,
}

/// Subscription handle to a tenant-scoped room on [`RealtimeHub`].
#[derive(Debug)]
pub struct RealtimeSubscription {
    rx: Option<broadcast::Receiver<RealtimeEvent>>,
    shutdown_rx: watch::Receiver<bool>,
    hub: Arc<RealtimeHubInner>,
    key: (String, String),
}

impl RealtimeSubscription {
    /// Receives the next event, lag notification, or shutdown signal.
    pub async fn recv(&mut self) -> RealtimeRecv {
        if *self.shutdown_rx.borrow() {
            return RealtimeRecv::Shutdown;
        }
        let Some(rx) = self.rx.as_mut() else {
            return RealtimeRecv::Closed;
        };
        tokio::select! {
            biased;
            res = self.shutdown_rx.changed() => {
                if res.is_ok() && *self.shutdown_rx.borrow() {
                    RealtimeRecv::Shutdown
                } else {
                    RealtimeRecv::Closed
                }
            }
            msg = rx.recv() => match msg {
                Ok(ev) => RealtimeRecv::Event(ev),
                Err(broadcast::error::RecvError::Lagged(skipped)) => RealtimeRecv::Lagged(skipped),
                Err(broadcast::error::RecvError::Closed) => RealtimeRecv::Closed,
            }
        }
    }
}

impl Drop for RealtimeSubscription {
    fn drop(&mut self) {
        // Drop our receiver before inspecting `receiver_count()` so it is no longer counted.
        drop(self.rx.take());
        // Why: Evict empty room channels and abort their pubsub pump tasks when the last
        // local subscriber disconnects so ephemeral rooms never leak memory or broker subscriptions.
        let mut channels = self.hub.channels.write();
        let should_evict = channels
            .get(&self.key)
            .is_some_and(|tx| tx.receiver_count() == 0);
        if should_evict {
            channels.remove(&self.key);
            if let Some(handle) = self.hub.pubsub_tasks.lock().remove(&self.key) {
                handle.abort();
            }
        }
    }
}

/// RAII guard tracking an active WebSocket or SSE connection for graceful shutdown drain.
#[derive(Debug)]
pub(crate) struct ConnectionGuard {
    inner: Arc<RealtimeHubInner>,
    tenant_id: Option<String>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(tenant_id) = &self.tenant_id {
            let mut counts = self.inner.tenant_connections.lock();
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                counts.entry(tenant_id.clone())
            {
                let next = entry.get().saturating_sub(1);
                if next == 0 {
                    entry.remove();
                } else {
                    *entry.get_mut() = next;
                }
            }
        }
        if self.inner.active_connections.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.drain_notify.notify_waiters();
        }
    }
}

#[derive(Debug)]
pub(crate) struct RealtimeHubInner {
    config: RealtimeConfig,
    node_id: String,
    channels: RwLock<HashMap<(String, String), broadcast::Sender<RealtimeEvent>>>,
    pubsub: Option<Arc<dyn PubSub>>,
    pubsub_tasks: Mutex<HashMap<(String, String), tokio::task::JoinHandle<()>>>,
    shutdown_tx: watch::Sender<bool>,
    active_connections: AtomicUsize,
    tenant_connections: Mutex<HashMap<String, usize>>,
    control_tx: broadcast::Sender<RealtimeControl>,
    drain_notify: Notify,
}

/// Multi-tenant real-time hub supporting WebSockets, SSE, and optional `PubSub` backplane.
#[derive(Debug, Clone)]
pub struct RealtimeHub {
    inner: Arc<RealtimeHubInner>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Default for RealtimeHub {
    fn default() -> Self {
        Self::new(RealtimeConfig::default())
    }
}

impl RealtimeHub {
    /// Creates a new [`RealtimeHub`] with the given configuration.
    pub fn new(config: RealtimeConfig) -> Self {
        let config = config.normalized();
        let (shutdown_tx, _) = watch::channel(false);
        let (control_tx, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(RealtimeHubInner {
                config,
                node_id: rume_foundation::id::uuid_v4().to_string(),
                channels: RwLock::new(HashMap::new()),
                pubsub: None,
                pubsub_tasks: Mutex::new(HashMap::new()),
                shutdown_tx,
                active_connections: AtomicUsize::new(0),
                tenant_connections: Mutex::new(HashMap::new()),
                control_tx,
                drain_notify: Notify::new(),
            }),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Attaches a distributed [`PubSub`] backplane for multi-instance fan-out.
    pub fn with_pubsub(self, pubsub: Arc<dyn PubSub>) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        let (control_tx, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(RealtimeHubInner {
                config: self.inner.config.clone(),
                node_id: self.inner.node_id.clone(),
                channels: RwLock::new(HashMap::new()),
                pubsub: Some(pubsub),
                pubsub_tasks: Mutex::new(HashMap::new()),
                shutdown_tx,
                active_connections: AtomicUsize::new(0),
                tenant_connections: Mutex::new(HashMap::new()),
                control_tx,
                drain_notify: Notify::new(),
            }),
            clock: Arc::clone(&self.clock),
        }
    }

    /// Returns this hub instance's unique `origin_node_id`.
    pub fn node_id(&self) -> &str {
        &self.inner.node_id
    }

    /// Returns the hub configuration.
    pub fn config(&self) -> &RealtimeConfig {
        &self.inner.config
    }

    /// Uses `clock` for wall-clock expiry of connections and tickets.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The clock driving connection expiry.
    pub(crate) fn clock(&self) -> &dyn rume_foundation::time::Clock {
        &*self.clock
    }

    /// Returns `true` if [`Self::shutdown`] has been triggered.
    pub fn is_shutting_down(&self) -> bool {
        *self.inner.shutdown_tx.borrow()
    }

    pub(crate) fn try_track_connection(
        &self,
        tenant_id: &str,
    ) -> Result<ConnectionGuard, RealtimeError> {
        let mut counts = self.inner.tenant_connections.lock();
        if self.inner.active_connections.load(Ordering::Acquire)
            >= self.inner.config.max_connections_global()
        {
            return Err(RealtimeError::LimitExceeded(
                "global connection limit reached".to_string(),
            ));
        }
        match counts.entry(tenant_id.to_string()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if *entry.get() >= self.inner.config.max_connections_per_tenant() {
                    return Err(RealtimeError::LimitExceeded(
                        "tenant connection limit reached".to_string(),
                    ));
                }
                *entry.get_mut() += 1;
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(1);
            }
        }
        self.inner.active_connections.fetch_add(1, Ordering::AcqRel);
        Ok(ConnectionGuard {
            inner: Arc::clone(&self.inner),
            tenant_id: Some(tenant_id.to_string()),
        })
    }

    /// Subscribes to server-to-connection control signals.
    pub(crate) fn subscribe_control(&self) -> broadcast::Receiver<RealtimeControl> {
        self.inner.control_tx.subscribe()
    }

    /// Requests that every active connection for `(tenant_id, subject)` close.
    ///
    /// Returns the number of connections that received the signal. Connections
    /// subscribe to the control channel when they start, so the count is a
    /// best-effort delivery metric, not a hard guarantee.
    pub fn disconnect_subject(
        &self,
        tenant_id: &str,
        subject: &str,
    ) -> Result<usize, RealtimeError> {
        Self::validate_segment("tenant_id", tenant_id)?;
        if subject.is_empty() || subject.chars().any(char::is_control) {
            return Err(RealtimeError::InvalidIdentifier {
                kind: "subject",
                value: subject
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect(),
            });
        }
        Ok(self
            .inner
            .control_tx
            .send(RealtimeControl::DisconnectSubject {
                tenant_id: tenant_id.to_string(),
                subject: subject.to_string(),
            })
            .unwrap_or(0))
    }

    pub(crate) fn validate_segment(kind: &'static str, value: &str) -> Result<(), RealtimeError> {
        const MAX_SEGMENT_LEN: usize = 200;
        // Why: '.' is allowed inside names such as `private-orders.42`; only the
        // traversal segments `.` and `..` are rejected.
        let rejects = value.is_empty()
            || value.len() > MAX_SEGMENT_LEN
            || value.contains(':')
            || value == "."
            || value == ".."
            || value.chars().any(|c| {
                c.is_control() || c.is_whitespace() || matches!(c, '*' | '?' | '>' | '[' | ']')
            });
        if rejects {
            return Err(RealtimeError::InvalidIdentifier {
                kind,
                value: value.to_string(),
            });
        }
        Ok(())
    }

    fn topic_for(tenant_id: &str, room: &str) -> String {
        format!("realtime:{tenant_id}:{room}")
    }

    async fn ensure_pubsub_pump(
        &self,
        tenant_id: &str,
        room: &str,
        tx: broadcast::Sender<RealtimeEvent>,
    ) -> Result<(), RealtimeError> {
        let Some(ref pubsub) = self.inner.pubsub else {
            return Ok(());
        };
        let key = (tenant_id.to_string(), room.to_string());
        {
            let mut tasks = self.inner.pubsub_tasks.lock();
            if let Some(existing) = tasks.get(&key) {
                // Why: a pub/sub pump task may exit on broker error or stream EOF while
                // local subscribers remain attached. Only treat an existing handle as active
                // if it has not finished; otherwise evict and respawn cleanly (`RC-17`).
                if !existing.is_finished() {
                    return Ok(());
                }
                tasks.remove(&key);
            }
        }

        let topic = Self::topic_for(tenant_id, room);
        let mut sub = pubsub
            .subscribe(&topic)
            .await
            .map_err(|e| RealtimeError::PubSub(e.to_string()))?;

        if self.is_shutting_down() {
            return Err(RealtimeError::ShuttingDown);
        }

        let node_id = self.inner.node_id.clone();
        let mut shutdown_rx = self.inner.shutdown_tx.subscribe();
        let handle = tokio::spawn(async move {
            // Why: `watch::Sender::subscribe()` marks the current value as seen, so if shutdown
            // was already signaled before `subscribe()`, `changed()` would never wake.
            if *shutdown_rx.borrow() {
                return;
            }
            loop {
                let msg = tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    msg = sub.recv() => msg,
                };
                match msg {
                    Ok(Some(ps_msg)) => {
                        match serde_json::from_slice::<PubSubEnvelope>(&ps_msg.payload) {
                            Ok(env) => {
                                // Why: ignore messages published by this node to prevent echo loops
                                // since local subscribers already received them directly via `tx.send`.
                                if env.origin_node_id != node_id {
                                    if let Err(err) = env.event.validate() {
                                        tracing::warn!(
                                            error = %err,
                                            topic = %ps_msg.topic,
                                            "dropping invalid pubsub realtime event"
                                        );
                                    } else {
                                        let _ = tx.send(env.event);
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %err, topic = %ps_msg.topic, "invalid pubsub envelope");
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(error = %err, "realtime pubsub subscription error");
                        break;
                    }
                }
            }
        });

        let mut tasks = self.inner.pubsub_tasks.lock();
        // Why: `initiate_shutdown` sets `shutdown_tx` to `true` before locking `pubsub_tasks`.
        // Re-checking `is_shutting_down()` while holding `pubsub_tasks` closes the race window
        // so a late pump handle can never be inserted as a zombie task after shutdown drains.
        if self.is_shutting_down() {
            handle.abort();
            return Err(RealtimeError::ShuttingDown);
        }
        match tasks.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(handle);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().is_finished() {
                    entry.insert(handle);
                } else {
                    handle.abort();
                }
            }
        }
        Ok(())
    }

    /// Publishes an event to `(tenant_id, room)`.
    pub async fn publish(
        &self,
        tenant_id: &str,
        room: &str,
        event: RealtimeEvent,
    ) -> Result<usize, RealtimeError> {
        Self::validate_segment("tenant_id", tenant_id)?;
        Self::validate_segment("room", room)?;
        event.validate()?;
        if self.is_shutting_down() {
            return Err(RealtimeError::ShuttingDown);
        }

        // Why: Look up existing local room channel without inserting a new entry so
        // publishing to rooms with no local subscribers never leaks channel map entries.
        let local_receivers = {
            let key = (tenant_id.to_string(), room.to_string());
            self.inner
                .channels
                .read()
                .get(&key)
                .and_then(|tx| tx.send(event.clone()).ok())
                .unwrap_or(0)
        };

        if let Some(ref pubsub) = self.inner.pubsub {
            let topic = Self::topic_for(tenant_id, room);
            let envelope = PubSubEnvelope {
                origin_node_id: self.inner.node_id.clone(),
                event,
            };
            let payload = serde_json::to_vec(&envelope)
                .map_err(|e| RealtimeError::PubSub(format!("serialize envelope: {e}")))?;
            pubsub
                .publish(&topic, &payload)
                .await
                .map_err(|e| RealtimeError::PubSub(e.to_string()))?;
        }

        Ok(local_receivers)
    }

    /// Subscribes to `(tenant_id, room)`.
    pub async fn subscribe(
        &self,
        tenant_id: &str,
        room: &str,
    ) -> Result<RealtimeSubscription, RealtimeError> {
        Self::validate_segment("tenant_id", tenant_id)?;
        Self::validate_segment("room", room)?;
        if self.is_shutting_down() {
            return Err(RealtimeError::ShuttingDown);
        }

        let key = (tenant_id.to_string(), room.to_string());
        // Why: Subscribe while holding the write lock and wrap `rx` in `RealtimeSubscription`
        // before awaiting `ensure_pubsub_pump` so concurrent drops cannot evict the room mid-setup
        // and any pump error automatically cleans up via `Drop`.
        let (tx, rx) = {
            let mut guard = self.inner.channels.write();
            if !guard.contains_key(&key) {
                let tenant_rooms = guard
                    .keys()
                    .filter(|(tenant, _)| tenant == tenant_id)
                    .count();
                if tenant_rooms >= self.inner.config.max_rooms_per_tenant() {
                    return Err(RealtimeError::LimitExceeded(
                        "tenant room limit reached".to_string(),
                    ));
                }
            }
            let tx = guard
                .entry(key.clone())
                .or_insert_with(|| broadcast::channel(self.inner.config.channel_capacity()).0)
                .clone();
            let rx = tx.subscribe();
            (tx, rx)
        };
        let sub = RealtimeSubscription {
            rx: Some(rx),
            shutdown_rx: self.inner.shutdown_tx.subscribe(),
            hub: Arc::clone(&self.inner),
            key,
        };
        self.ensure_pubsub_pump(tenant_id, room, tx).await?;

        Ok(sub)
    }

    /// Broadcasts the shutdown signal to all active WebSocket and SSE streams and
    /// aborts background pub/sub pump tasks without waiting for connections to drain.
    pub fn initiate_shutdown(&self) {
        self.inner.shutdown_tx.send_replace(true);
        let handles: Vec<_> = {
            let mut tasks = self.inner.pubsub_tasks.lock();
            tasks.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            handle.abort();
        }
    }

    /// Waits up to `shutdown_drain_timeout` for all active WebSocket and SSE
    /// connections to close.
    pub async fn wait_drained(&self) {
        if self.inner.active_connections.load(Ordering::Acquire) == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + self.inner.config.shutdown_drain_timeout();
        loop {
            // Why: Register and `.enable()` the waiter before checking `active_connections`
            // so a `ConnectionGuard::drop` calling `notify_waiters()` between the load and
            // the await cannot cause a lost wakeup that stalls until `deadline`.
            let notified = self.inner.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.active_connections.load(Ordering::Acquire) == 0 {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                tracing::warn!(
                    remaining = self.inner.active_connections.load(Ordering::Acquire),
                    "realtime shutdown drain timeout elapsed"
                );
                break;
            }
        }
    }

    /// Signals graceful shutdown to all active WebSocket and SSE streams and waits
    /// up to `shutdown_drain_timeout` for them to close.
    pub async fn shutdown(&self) {
        self.initiate_shutdown();
        self.wait_drained().await;
    }
}

impl rume_foundation::runtime::RuntimeService for RealtimeHub {
    fn name(&self) -> &'static str {
        "realtime"
    }

    fn role(&self) -> rume_foundation::runtime::RuntimeRole {
        // Realtime is part of serving HTTP, so it runs for both `All` and `Server`.
        rume_foundation::runtime::RuntimeRole::Server
    }

    fn begin_shutdown(&self) {
        // Stop accepting new streams as soon as the signal arrives; `start`'s
        // drain handle waits for the existing ones.
        self.initiate_shutdown();
    }

    fn start(
        &self,
    ) -> rume_foundation::runtime::BoxFuture<
        '_,
        Result<rume_foundation::runtime::RuntimeHandle, rume_foundation::runtime::RuntimeError>,
    > {
        let hub = self.clone();
        Box::pin(async move {
            // Why no `RuntimeTaskGuard`: the hub's long-lived work is a dynamic
            // set of per-room pub/sub pumps, not one owned loop. A pump that
            // exits is recoverable by design (it is respawned on the next
            // `ensure_pubsub_pump`), so reporting it as a service failure would
            // flip readiness for a transient broker error. Connection tasks are
            // drained by `shutdown`, whose outcome is published below.
            let (status_tx, status_rx) =
                tokio::sync::watch::channel(rume_foundation::runtime::RuntimeStatus::Running);
            Ok(rume_foundation::runtime::RuntimeHandle::monitored(
                "realtime",
                move |_timeout| {
                    Box::pin(async move {
                        hub.shutdown().await;
                        status_tx.send_replace(rume_foundation::runtime::RuntimeStatus::Stopped);
                        true
                    })
                },
                status_rx,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_messaging::pubsub::InMemoryPubSub;

    #[test]
    fn config_rejects_zero_capacity_and_builders_clamp() {
        let invalid = RealtimeConfig {
            channel_capacity: 0,
            ..RealtimeConfig::default()
        };
        assert!(matches!(invalid.validate(), Err(RealtimeError::Config(_))));
        assert!(
            RealtimeHub::new(invalid).config().channel_capacity() >= 1,
            "the hub normalizes capacity before creating broadcast channels"
        );
        assert_eq!(
            RealtimeConfig::default()
                .with_channel_capacity(0)
                .channel_capacity(),
            1
        );
        assert_eq!(
            RealtimeConfig::default()
                .with_max_message_size(0)
                .max_message_size(),
            1
        );
        assert_eq!(
            RealtimeConfig::default()
                .with_heartbeat_interval(Duration::ZERO)
                .heartbeat_interval(),
            Duration::from_millis(1),
            "a zero interval would panic tokio::time::interval"
        );
        assert_eq!(
            RealtimeHub::new(RealtimeConfig {
                heartbeat_interval: Duration::ZERO,
                ..RealtimeConfig::default()
            })
            .config()
            .heartbeat_interval(),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn realtime_event_excludes_only_the_matching_socket() {
        let event = RealtimeEvent::new("e", serde_json::json!({})).except_socket("tab-a");
        assert!(event.is_excluded_for("tab-a"));
        assert!(!event.is_excluded_for("tab-b"));
        assert!(!RealtimeEvent::new("e", serde_json::json!({})).is_excluded_for("tab-a"));
    }

    #[test]
    fn outbound_ws_event_json_omits_socket_id() {
        let event = RealtimeEvent::new("e", serde_json::json!({ "x": 1 })).except_socket("tab-a");
        let value = serde_json::to_value(&event).expect("serialize");
        assert!(
            value.get("socket_id").is_none(),
            "socket_id must never be serialized to clients"
        );
    }

    #[test]
    fn sender_exclusion_still_skips_originating_socket() {
        let event = RealtimeEvent::new("e", serde_json::json!({})).except_socket("tab-a");
        assert!(event.is_excluded_for("tab-a"));
        assert!(!event.is_excluded_for("tab-b"));
    }

    #[test]
    fn realtime_event_routing_metadata_is_additive_on_the_wire() {
        let plain = RealtimeEvent::new("e", serde_json::json!({ "x": 1 }));
        let value = serde_json::to_value(&plain).expect("serialize");
        assert!(
            value.get("socket_id").is_none(),
            "absent routing metadata must not change the legacy wire shape"
        );

        let excluded = plain.except_socket("tab-a");
        let value = serde_json::to_value(&excluded).expect("serialize");
        assert!(
            value.get("socket_id").is_none(),
            "socket_id is server-side routing state and must never reach the wire"
        );
        assert!(excluded.is_excluded_for("tab-a"));

        // Internal pub/sub envelopes may still carry the field on deserialize.
        let internal = serde_json::json!({
            "event": "e",
            "data": { "x": 1 },
            "socket_id": "tab-a"
        });
        let decoded: RealtimeEvent = serde_json::from_value(internal).expect("deserialize");
        assert_eq!(decoded.socket_id.as_deref(), Some("tab-a"));
    }

    #[tokio::test]
    async fn realtime_hub_evicts_empty_rooms_and_pubsub_tasks_on_drop() {
        let pubsub = Arc::new(InMemoryPubSub::new());
        let hub = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(pubsub);

        for i in 0..100 {
            let sub = hub
                .subscribe("acme", &format!("ephemeral-{i}"))
                .await
                .expect("subscribe");
            drop(sub);
        }

        assert!(
            hub.inner.channels.read().is_empty(),
            "channels map must be empty after dropping all room subscriptions"
        );
        assert!(
            hub.inner.pubsub_tasks.lock().is_empty(),
            "pubsub_tasks map must be empty after dropping all room subscriptions"
        );
    }

    #[tokio::test]
    async fn wait_drained_wakes_promptly_when_last_connection_drops() {
        let hub = RealtimeHub::new(
            RealtimeConfig::default().with_shutdown_drain_timeout(Duration::from_secs(10)),
        );

        for _ in 0..50 {
            let guard = hub
                .try_track_connection("test-tenant")
                .expect("connection within limits");
            let hub_clone = hub.clone();
            let waiter = tokio::spawn(async move {
                let start = tokio::time::Instant::now();
                hub_clone.wait_drained().await;
                start.elapsed()
            });
            tokio::task::yield_now().await;
            drop(guard);

            let elapsed = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .expect("wait_drained must not stall on lost wakeup")
                .expect("waiter task should not panic");
            assert!(
                elapsed < Duration::from_secs(2),
                "wait_drained took {elapsed:?}, expected prompt wakeup well below 10s timeout"
            );
        }
    }

    #[tokio::test]
    async fn connection_and_room_caps_are_enforced() {
        let hub = RealtimeHub::new(
            RealtimeConfig::default()
                .with_max_connections_per_tenant(1)
                .with_max_rooms_per_tenant(1),
        );

        let guard = hub
            .try_track_connection("acme")
            .expect("first connection fits");
        assert!(matches!(
            hub.try_track_connection("acme"),
            Err(RealtimeError::LimitExceeded(_))
        ));
        drop(guard);
        assert!(
            hub.try_track_connection("acme").is_ok(),
            "dropping a connection frees its slot"
        );

        let sub = hub.subscribe("acme", "room-1").await.expect("first room");
        assert!(matches!(
            hub.subscribe("acme", "room-2").await,
            Err(RealtimeError::LimitExceeded(_))
        ));
        drop(sub);
        assert!(hub.subscribe("acme", "room-2").await.is_ok());
    }

    #[tokio::test]
    async fn gated_pubsub_subscribe_during_initiate_shutdown_leaves_pubsub_tasks_empty() {
        use rume_messaging::pubsub::{PubSubError, PubSubMessage, PubSubSubscription};

        #[derive(Debug)]
        struct DummySubscription;

        impl PubSubSubscription for DummySubscription {
            fn recv(
                &mut self,
            ) -> rume_messaging::outbox::repository::BoxFuture<
                '_,
                Result<Option<PubSubMessage>, PubSubError>,
            > {
                Box::pin(async { std::future::pending().await })
            }
        }

        #[derive(Debug)]
        struct GatedPubSub {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl PubSub for GatedPubSub {
            fn publish<'a>(
                &'a self,
                _topic: &'a str,
                _payload: &'a [u8],
            ) -> rume_messaging::outbox::repository::BoxFuture<'a, Result<(), PubSubError>>
            {
                Box::pin(async { Ok(()) })
            }

            fn subscribe<'a>(
                &'a self,
                _topic: &'a str,
            ) -> rume_messaging::outbox::repository::BoxFuture<
                'a,
                Result<Box<dyn PubSubSubscription>, PubSubError>,
            > {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(Box::new(DummySubscription) as Box<dyn PubSubSubscription>)
                })
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let pubsub = Arc::new(GatedPubSub {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let hub = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(pubsub);

        let hub_clone = hub.clone();
        let sub_task = tokio::spawn(async move { hub_clone.subscribe("acme", "room-1").await });

        entered.notified().await;
        hub.initiate_shutdown();
        release.notify_one();

        let res = sub_task.await.expect("subscribe task must not panic");
        assert!(
            matches!(res, Err(RealtimeError::ShuttingDown)),
            "expected ShuttingDown when shutdown races with pubsub.subscribe, got {res:?}"
        );
        assert!(
            hub.inner.pubsub_tasks.lock().is_empty(),
            "pubsub_tasks must remain empty after shutdown race"
        );
    }

    #[tokio::test]
    async fn ensure_pubsub_pump_respawns_finished_pump_task() {
        use rume_messaging::pubsub::{PubSubError, PubSubMessage, PubSubSubscription};
        use std::sync::atomic::AtomicUsize;

        #[derive(Debug)]
        struct OneShotEofSubscription;

        impl PubSubSubscription for OneShotEofSubscription {
            fn recv(
                &mut self,
            ) -> rume_messaging::outbox::repository::BoxFuture<
                '_,
                Result<Option<PubSubMessage>, PubSubError>,
            > {
                Box::pin(async { Ok(None) })
            }
        }

        #[derive(Debug)]
        struct LiveSubscription {
            sent: bool,
            payload: Vec<u8>,
        }

        impl PubSubSubscription for LiveSubscription {
            fn recv(
                &mut self,
            ) -> rume_messaging::outbox::repository::BoxFuture<
                '_,
                Result<Option<PubSubMessage>, PubSubError>,
            > {
                if !self.sent {
                    self.sent = true;
                    let payload = self.payload.clone();
                    Box::pin(async move {
                        Ok(Some(PubSubMessage {
                            topic: "realtime:acme:room-respawn".to_string(),
                            payload,
                        }))
                    })
                } else {
                    Box::pin(async { std::future::pending().await })
                }
            }
        }

        #[derive(Debug)]
        struct FlakyOncePubSub {
            calls: AtomicUsize,
            payload: Vec<u8>,
        }

        impl PubSub for FlakyOncePubSub {
            fn publish<'a>(
                &'a self,
                _topic: &'a str,
                _payload: &'a [u8],
            ) -> rume_messaging::outbox::repository::BoxFuture<'a, Result<(), PubSubError>>
            {
                Box::pin(async { Ok(()) })
            }

            fn subscribe<'a>(
                &'a self,
                _topic: &'a str,
            ) -> rume_messaging::outbox::repository::BoxFuture<
                'a,
                Result<Box<dyn PubSubSubscription>, PubSubError>,
            > {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let payload = self.payload.clone();
                Box::pin(async move {
                    if n == 0 {
                        Ok(Box::new(OneShotEofSubscription) as Box<dyn PubSubSubscription>)
                    } else {
                        Ok(Box::new(LiveSubscription {
                            sent: false,
                            payload,
                        }) as Box<dyn PubSubSubscription>)
                    }
                })
            }
        }

        let envelope = PubSubEnvelope {
            origin_node_id: "remote-node".to_string(),
            event: RealtimeEvent::new("ping", serde_json::json!({"ok": true})),
        };
        let pubsub = Arc::new(FlakyOncePubSub {
            calls: AtomicUsize::new(0),
            payload: serde_json::to_vec(&envelope).unwrap(),
        });
        let hub = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(pubsub.clone());

        // First subscriber triggers pump 1, which immediately exits on EOF.
        let mut sub1 = hub
            .subscribe("acme", "room-respawn")
            .await
            .expect("first subscribe");
        for _ in 0..20 {
            let finished = hub
                .inner
                .pubsub_tasks
                .lock()
                .get(&("acme".to_string(), "room-respawn".to_string()))
                .is_some_and(tokio::task::JoinHandle::is_finished);
            if finished {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(pubsub.calls.load(Ordering::SeqCst), 1);

        // Second subscriber while `sub1` is still alive must detect the finished pump and respawn it.
        let mut sub2 = hub
            .subscribe("acme", "room-respawn")
            .await
            .expect("second subscribe");
        assert_eq!(pubsub.calls.load(Ordering::SeqCst), 2);

        let ev1 = tokio::time::timeout(Duration::from_secs(1), sub1.recv())
            .await
            .expect("sub1 should receive event from respawned pump");
        let ev2 = tokio::time::timeout(Duration::from_secs(1), sub2.recv())
            .await
            .expect("sub2 should receive event from respawned pump");
        assert!(matches!(ev1, RealtimeRecv::Event(e) if e.event == "ping"));
        assert!(matches!(ev2, RealtimeRecv::Event(e) if e.event == "ping"));
    }

    #[tokio::test]
    async fn pubsub_error_into_response_uses_problem_json_without_leaking_raw_message() {
        use axum::body::to_bytes;
        use axum::http::header::CONTENT_TYPE;

        let raw_secret_err = "redis://admin:s3cr3t@10.0.4.12:6379 TLS certificate verify failed";
        let resp = RealtimeError::PubSub(raw_secret_err.to_string()).into_response();

        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/problem+json")
        );

        let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("read response body");
        let body = String::from_utf8_lossy(&body_bytes);
        assert!(
            !body.contains("s3cr3t"),
            "response body leaked secret: {body}"
        );
        assert!(
            !body.contains("10.0.4.12"),
            "response body leaked internal host: {body}"
        );
        assert!(
            !body.contains("TLS certificate verify failed"),
            "response body leaked raw transport error: {body}"
        );
    }
}
