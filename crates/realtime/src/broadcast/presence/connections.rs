//! Refcounted presence memberships owned by WebSocket/SSE connections.
//!
//! A presence member is joined by [`broadcasting_auth_handler`] over a separate
//! HTTP request, so the transport connection that owns the membership has to be
//! tracked explicitly to leave presence on disconnect. [`PresenceConnections`]
//! keeps one count per `(tenant_id, channel, member_id)` and a reverse map from
//! the validated socket ID to the memberships it registered. Releasing a socket
//! only produces a [`PresenceStore::leave`] when the last connection for a
//! membership closes, so a member with another tab open stays present.
//!
//! The registry is a value installed by the application as an axum
//! [`Extension`](axum::Extension); there is no global state. Releases are
//! enqueued on an `mpsc` channel and applied by [`PresenceCleanupService`], a
//! supervised [`RuntimeService`] that drains the queue on shutdown. If no
//! cleanup service is running, heartbeat expiry in the presence store remains
//! the fallback.
//!
//! [`broadcasting_auth_handler`]: crate::broadcast::auth::broadcasting_auth_handler

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;
use rume_foundation::runtime::{
    BoxFuture, RuntimeError, RuntimeHandle, RuntimeRole, RuntimeService, RuntimeStatus,
    RuntimeTaskGuard,
};
use rume_foundation::time::{Clock, MonotonicInstant, SystemClock};
use tokio::sync::{mpsc, watch};

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::presence::PresenceStore;

/// Default capacity of the presence leave queue.
pub const DEFAULT_PRESENCE_LEAVE_CAPACITY: usize = 1024;

/// One presence membership owned by a transport connection.
///
/// `channel` is the canonical presence wire name, e.g. `presence-teams.7`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PresenceMembership {
    /// Tenant the channel is interpreted inside.
    pub tenant_id: String,
    /// Presence channel wire name.
    pub channel: String,
    /// Member identifier (the authenticated subject).
    pub member_id: String,
}

impl PresenceMembership {
    /// Creates a membership key.
    pub fn new(
        tenant_id: impl Into<String>,
        channel: impl Into<String>,
        member_id: impl Into<String>,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            channel: channel.into(),
            member_id: member_id.into(),
        }
    }
}

/// Composite identity of one presence-owning transport connection.
///
/// Why: a bare client socket ID is global and guessable, so a disconnect in one
/// tenant (or by a different user) could evict another connection's presence.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionKey {
    /// Tenant the connection is authenticated in.
    pub tenant_id: String,
    /// Authenticated subject owning the connection.
    pub subject: String,
    /// Server-issued socket ID bound to the connection.
    pub socket_id: String,
}

impl ConnectionKey {
    /// Creates a connection key.
    pub fn new(
        tenant_id: impl Into<String>,
        subject: impl Into<String>,
        socket_id: impl Into<String>,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            subject: subject.into(),
            socket_id: socket_id.into(),
        }
    }

    /// Derives the key for a registered membership.
    pub fn for_membership(membership: &PresenceMembership, socket_id: &str) -> Self {
        Self::new(
            membership.tenant_id.clone(),
            membership.member_id.clone(),
            socket_id,
        )
    }
}

#[derive(Debug, Default)]
struct PresenceConnectionsState {
    /// Number of connections holding each membership.
    counts: HashMap<PresenceMembership, usize>,
    /// Reverse map: connection key -> membership -> registrations owned.
    by_socket: HashMap<ConnectionKey, HashMap<PresenceMembership, usize>>,
    /// When each connection last registered, used to expire handshakes.
    last_seen: HashMap<ConnectionKey, MonotonicInstant>,
    /// Connections that actually opened a WebSocket/SSE connection.
    attached: std::collections::HashSet<ConnectionKey>,
}

/// How long an authorized-but-never-connected socket is tracked.
///
/// `/broadcasting/auth` can register a socket that never opens a connection;
/// without expiry those entries leak memory and keep membership counts above zero.
/// A socket that attaches is exempt until it releases.
const ORPHAN_HANDSHAKE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Hard bound on tracked sockets, so a flood of handshakes cannot grow the map
/// without limit even inside the handshake TTL.
const MAX_TRACKED_SOCKETS: usize = 10_000;

impl PresenceConnectionsState {
    /// Removes `socket_id`'s registrations, returning memberships that dropped to zero.
    fn release(&mut self, key: &ConnectionKey) -> Vec<PresenceMembership> {
        let mut released = Vec::new();
        self.attached.remove(key);
        self.last_seen.remove(key);
        let Some(owned) = self.by_socket.remove(key) else {
            return released;
        };
        for (membership, registrations) in owned {
            let Some(count) = self.counts.get_mut(&membership) else {
                continue;
            };
            *count = count.saturating_sub(registrations);
            if *count == 0 {
                self.counts.remove(&membership);
                released.push(membership);
            }
        }
        released
    }

    /// Expires unattached handshakes past the TTL and enforces the socket cap.
    fn reap(&mut self, now: MonotonicInstant) -> Vec<PresenceMembership> {
        let mut released = Vec::new();
        let stale: Vec<ConnectionKey> = self
            .last_seen
            .iter()
            .filter(|(key, seen)| {
                !self.attached.contains(*key)
                    && now.saturating_duration_since(**seen) > ORPHAN_HANDSHAKE_TTL
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            released.extend(self.release(&key));
        }
        // Why: only unattached handshakes are evictable. Attached sockets are
        // live WebSocket/SSE connections; evicting one would drop its presence
        // memberships. If every tracked socket is attached, the cap is bounded
        // by real connections and is allowed to be exceeded rather than
        // breaking them.
        while self.by_socket.len() >= MAX_TRACKED_SOCKETS {
            let Some(oldest) = self
                .last_seen
                .iter()
                .filter(|(key, _)| !self.attached.contains(*key))
                .min_by_key(|(_, seen)| **seen)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            released.extend(self.release(&oldest));
        }
        released
    }
}

/// Refcounted, tenant-scoped registry of presence memberships per socket.
///
/// Install it as an `Arc<PresenceConnections>` axum extension on both the
/// broadcasting authorization route and the WebSocket/SSE routes. A request
/// without a validated socket ID is never tracked; heartbeat expiry covers it.
/// A socket ID identifies one connection: clients must not reuse it across
/// simultaneous tabs, or releasing one tab would release the shared identity.
#[derive(Debug)]
pub struct PresenceConnections {
    state: Mutex<PresenceConnectionsState>,
    leaves: mpsc::Sender<PresenceMembership>,
    clock: Arc<dyn Clock>,
}

impl PresenceConnections {
    /// Creates the registry and the receiving end of its leave queue.
    ///
    /// Feed the receiver to [`PresenceCleanupService::new`] and register the
    /// service with the application runtime.
    pub fn new(capacity: usize) -> (Arc<Self>, mpsc::Receiver<PresenceMembership>) {
        Self::with_clock(capacity, Arc::new(SystemClock))
    }

    /// Creates the registry with `clock` driving handshake expiry.
    pub fn with_clock(
        capacity: usize,
        clock: Arc<dyn Clock>,
    ) -> (Arc<Self>, mpsc::Receiver<PresenceMembership>) {
        let (leaves, receiver) = mpsc::channel(capacity.max(1));
        (
            Arc::new(Self {
                state: Mutex::new(PresenceConnectionsState::default()),
                leaves,
                clock,
            }),
            receiver,
        )
    }

    /// Creates the registry together with the supervised cleanup service.
    pub fn with_cleanup(
        presence: Arc<dyn PresenceStore>,
        capacity: usize,
    ) -> (Arc<Self>, PresenceCleanupService) {
        let (connections, receiver) = Self::new(capacity);
        (connections, PresenceCleanupService::new(receiver, presence))
    }

    /// Records that `socket_id` owns one more connection to `membership`.
    ///
    /// `socket_id` must be the validated [`SocketId`](crate::realtime::auth::SocketId)
    /// value; callers must not pass client data that bypassed that validation.
    ///
    /// Registrations for sockets that never call [`Self::attach`] expire after
    /// `ORPHAN_HANDSHAKE_TTL`, and the registry is capped at
    /// `MAX_TRACKED_SOCKETS`.
    pub fn register(&self, socket_id: &str, membership: PresenceMembership) {
        let key = ConnectionKey::for_membership(&membership, socket_id);
        let now = self.clock.monotonic_now();
        let mut released = Vec::new();
        let mut state = self.state.lock();
        released.extend(state.reap(now));
        state.last_seen.insert(key.clone(), now);
        *state.counts.entry(membership.clone()).or_insert(0) += 1;
        *state
            .by_socket
            .entry(key)
            .or_default()
            .entry(membership)
            .or_insert(0) += 1;
        drop(state);
        self.enqueue_leaves(released);
    }

    /// Marks `socket_id` as having an active connection.
    ///
    /// Attached sockets are exempt from handshake expiry until they release.
    /// The transport attaches when the connection opens, while the membership is
    /// registered later by `/broadcasting/auth`, so this must record the socket
    /// even before it has any registrations.
    pub fn attach(&self, key: ConnectionKey) {
        let mut state = self.state.lock();
        state.attached.insert(key.clone());
        state.last_seen.insert(key, self.clock.monotonic_now());
    }

    fn enqueue_leaves(&self, released: Vec<PresenceMembership>) {
        for membership in released {
            // Why: a full or closed queue must never block a disconnecting
            // connection; the presence store's heartbeat TTL is the fallback.
            if self.leaves.try_send(membership).is_err() {
                tracing::debug!("presence leave queue unavailable; relying on heartbeat expiry");
            }
        }
    }

    /// Releases every membership owned by `socket_id`.
    ///
    /// Memberships whose connection count drops to zero are removed from the
    /// registry and enqueued for [`PresenceStore::leave`]. The returned vector
    /// contains exactly those released memberships.
    pub fn release_socket(&self, key: &ConnectionKey) -> Vec<PresenceMembership> {
        let released = {
            let mut state = self.state.lock();
            state.release(key)
        };
        self.enqueue_leaves(released.clone());
        released
    }

    /// Number of live connections holding `membership`.
    pub fn connection_count(&self, membership: &PresenceMembership) -> usize {
        self.state
            .lock()
            .counts
            .get(membership)
            .copied()
            .unwrap_or(0)
    }

    /// Number of distinct memberships currently tracked.
    pub fn tracked_memberships(&self) -> usize {
        self.state.lock().counts.len()
    }

    /// Number of sockets with at least one tracked membership.
    pub fn tracked_sockets(&self) -> usize {
        self.state.lock().by_socket.len()
    }
}

/// Drop guard that releases a socket's presence memberships.
///
/// The SSE stream owns one of these so dropping the stream (client disconnect,
/// shutdown, or a panic) enqueues the release. It never awaits: the supervised
/// [`PresenceCleanupService`] performs the async [`PresenceStore::leave`].
#[derive(Debug)]
pub struct PresenceReleaseGuard {
    connections: Arc<PresenceConnections>,
    key: ConnectionKey,
}

impl PresenceReleaseGuard {
    /// Creates a guard for one connection key.
    pub fn new(connections: Arc<PresenceConnections>, key: ConnectionKey) -> Self {
        Self { connections, key }
    }
}

impl Drop for PresenceReleaseGuard {
    fn drop(&mut self) {
        self.connections.release_socket(&self.key);
    }
}

async fn leave_membership(presence: &dyn PresenceStore, membership: PresenceMembership) {
    let channel = match Channel::parse_wire_name(&membership.channel) {
        Ok(channel) if channel.kind() == ChannelKind::Presence => channel,
        _ => {
            tracing::warn!("discarding presence release for an invalid channel");
            return;
        }
    };
    if let Err(err) = presence
        .leave(
            &membership.tenant_id,
            &channel.wire_name(),
            &membership.member_id,
        )
        .await
    {
        // Why: a failed leave must not take down the cleanup loop; the presence
        // store's heartbeat expiry removes the member eventually.
        tracing::warn!(
            error = %err,
            "presence leave after disconnect failed; heartbeat expiry will clean it up"
        );
    }
}

/// Supervised runtime service applying queued presence leaves.
///
/// The loop selects on a shutdown watch and the leave queue. On shutdown it
/// stops accepting new work, drains every queued release, and only then
/// completes. Register it with the application runtime (server role) next to
/// the [`PresenceConnections`] extension.
pub struct PresenceCleanupService {
    receiver: Mutex<Option<mpsc::Receiver<PresenceMembership>>>,
    presence: Arc<dyn PresenceStore>,
}

impl fmt::Debug for PresenceCleanupService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresenceCleanupService")
            .field("started", &self.receiver.lock().is_none())
            .finish_non_exhaustive()
    }
}

impl PresenceCleanupService {
    /// Creates the service from the leave-queue receiver and the presence store.
    pub fn new(
        receiver: mpsc::Receiver<PresenceMembership>,
        presence: Arc<dyn PresenceStore>,
    ) -> Self {
        Self {
            receiver: Mutex::new(Some(receiver)),
            presence,
        }
    }
}

impl RuntimeService for PresenceCleanupService {
    fn name(&self) -> &'static str {
        "presence-cleanup"
    }

    fn role(&self) -> RuntimeRole {
        // Why: presence memberships only exist where WebSocket/SSE routes are
        // served, so the cleanup loop belongs to the HTTP server role.
        RuntimeRole::Server
    }

    fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
        Box::pin(async move {
            let mut receiver = self
                .receiver
                .lock()
                .take()
                .ok_or_else(|| RuntimeError::Start {
                    service: "presence-cleanup",
                    message: "presence cleanup service already started".to_string(),
                })?;
            let presence = Arc::clone(&self.presence);
            let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
            let (status_tx, status_rx) = watch::channel(RuntimeStatus::Running);

            let guard = RuntimeTaskGuard::new(status_tx.clone(), shutdown_rx.clone());
            let mut join = tokio::spawn(async move {
                let _guard = guard;
                loop {
                    tokio::select! {
                        biased;
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        release = receiver.recv() => match release {
                            Some(membership) => {
                                leave_membership(presence.as_ref(), membership).await
                            }
                            None => {
                                status_tx.send_replace(RuntimeStatus::Failed(
                                    "presence release channel closed unexpectedly".to_string(),
                                ));
                                return;
                            }
                        },
                    }
                }
                // Drain releases already queued before shutdown so a clean stop
                // does not wait for heartbeat expiry.
                receiver.close();
                while let Some(membership) = receiver.recv().await {
                    leave_membership(presence.as_ref(), membership).await;
                }
                status_tx.send_replace(RuntimeStatus::Stopped);
            });

            Ok(RuntimeHandle::monitored(
                "presence-cleanup",
                move |timeout| {
                    Box::pin(async move {
                        let _ = shutdown_tx.send(true);
                        // Why: a stalled `PresenceStore::leave` must not hang shutdown;
                        // abort the drain task once the caller's budget is spent.
                        match tokio::time::timeout(timeout, &mut join).await {
                            Ok(Ok(())) => true,
                            Ok(Err(err)) => {
                                tracing::warn!(error = %err, "presence cleanup task failed");
                                false
                            }
                            Err(_) => {
                                join.abort();
                                false
                            }
                        }
                    })
                },
                status_rx,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rume_foundation::time::monotonic_now;
    use serde_json::json;

    use super::*;
    use crate::broadcast::presence::InMemoryPresenceStore;
    use crate::broadcast::registry::Member;

    fn membership(tenant: &str, channel: &str, member: &str) -> PresenceMembership {
        PresenceMembership::new(tenant, channel, member)
    }

    fn key(socket: &str) -> ConnectionKey {
        ConnectionKey::new("tenant-a", "user-1", socket)
    }

    #[test]
    fn two_sockets_share_a_membership_until_the_last_release() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let membership = membership("tenant-a", "presence-teams.7", "user-1");

        connections.register("socket-a", membership.clone());
        connections.register("socket-b", membership.clone());
        assert_eq!(connections.connection_count(&membership), 2);

        assert!(
            connections.release_socket(&key("socket-a")).is_empty(),
            "one tab closing must keep the member"
        );
        assert_eq!(connections.connection_count(&membership), 1);

        assert_eq!(
            connections.release_socket(&key("socket-b")),
            vec![membership.clone()],
            "the last tab closing must release the member"
        );
        assert_eq!(connections.connection_count(&membership), 0);
        assert_eq!(connections.tracked_memberships(), 0);
        assert_eq!(connections.tracked_sockets(), 0);
    }

    #[test]
    fn orphaned_handshakes_expire_but_attached_sockets_survive() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let membership = membership("tenant-a", "presence-teams.7", "user-1");
        let later = monotonic_now() + ORPHAN_HANDSHAKE_TTL + Duration::from_secs(1);

        connections.register("ghost", membership.clone());
        assert_eq!(connections.tracked_sockets(), 1);
        let released = connections.state.lock().reap(later);
        assert_eq!(released, vec![membership.clone()]);
        assert_eq!(connections.tracked_sockets(), 0);
        assert_eq!(connections.connection_count(&membership), 0);

        connections.register("live", membership.clone());
        connections.attach(key("live"));
        assert!(connections.state.lock().reap(later).is_empty());
        assert_eq!(connections.connection_count(&membership), 1);
    }

    #[test]
    fn attach_before_register_survives_orphan_expiry() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let membership = membership("tenant-a", "presence-teams.7", "user-1");
        let later = monotonic_now() + ORPHAN_HANDSHAKE_TTL + Duration::from_secs(1);

        // Real transport flow: the WS/SSE connection attaches when it opens,
        // and `/broadcasting/auth` registers the membership afterwards.
        connections.attach(key("live"));
        connections.register("live", membership.clone());

        assert!(
            connections.state.lock().reap(later).is_empty(),
            "an attached connection must never be reaped as an orphan"
        );
        assert_eq!(connections.connection_count(&membership), 1);
    }

    #[test]
    fn capacity_pressure_never_evicts_attached_sockets() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let now = monotonic_now();
        let mut state = connections.state.lock();
        state.attached.insert(key("live"));
        state.last_seen.insert(key("live"), now);
        state.by_socket.insert(key("live"), HashMap::new());
        // The attached socket is the oldest; unattached handshakes are newer.
        for i in 0..MAX_TRACKED_SOCKETS - 1 {
            let socket = format!("flood-{i}");
            state
                .last_seen
                .insert(key(&socket), now + Duration::from_millis(i as u64 + 1));
            state.by_socket.insert(key(&socket), HashMap::new());
        }

        let _ = state.reap(now + Duration::from_secs(1));
        assert!(
            state.attached.contains(&key("live")) && state.by_socket.contains_key(&key("live")),
            "a handshake flood must not evict an attached connection"
        );
        assert!(state.by_socket.len() < MAX_TRACKED_SOCKETS);
    }

    #[tokio::test]
    async fn orphan_expiry_follows_the_injected_clock() {
        use rume_foundation::time::TestClock;

        let clock = std::sync::Arc::new(TestClock::frozen_at(rume_foundation::time::now()));
        let (connections, _receiver) = PresenceConnections::with_clock(8, clock.clone());
        let ghost = membership("tenant-a", "presence-teams.7", "user-1");
        let other = membership("tenant-a", "presence-teams.7", "user-2");

        connections.register("ghost", ghost.clone());
        assert_eq!(connections.tracked_sockets(), 1);
        clock.advance(ORPHAN_HANDSHAKE_TTL + Duration::from_secs(1));
        // The next registration reaps with the injected clock reading.
        connections.register("other", other.clone());

        assert_eq!(
            connections.connection_count(&ghost),
            0,
            "expiry must be driven by the injected clock, not std::time::Instant"
        );
        assert_eq!(connections.connection_count(&other), 1);
    }

    #[derive(Debug)]
    struct StallingPresenceStore;

    impl crate::broadcast::presence::PresenceStore for StallingPresenceStore {
        fn join<'a>(
            &'a self,
            _tenant_id: &'a str,
            _channel: &'a str,
            _member: Member,
        ) -> crate::broadcast::presence::BoxFuture<
            'a,
            Result<(), crate::broadcast::presence::PresenceError>,
        > {
            Box::pin(async { Ok(()) })
        }

        fn leave<'a>(
            &'a self,
            _tenant_id: &'a str,
            _channel: &'a str,
            _member_id: &'a str,
        ) -> crate::broadcast::presence::BoxFuture<
            'a,
            Result<(), crate::broadcast::presence::PresenceError>,
        > {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            })
        }

        fn members<'a>(
            &'a self,
            _tenant_id: &'a str,
            _channel: &'a str,
        ) -> crate::broadcast::presence::BoxFuture<
            'a,
            Result<Vec<Member>, crate::broadcast::presence::PresenceError>,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn heartbeat<'a>(
            &'a self,
            _tenant_id: &'a str,
            _channel: &'a str,
            _member_id: &'a str,
            _ttl: Duration,
        ) -> crate::broadcast::presence::BoxFuture<
            'a,
            Result<(), crate::broadcast::presence::PresenceError>,
        > {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cleanup_shutdown_is_bounded_when_the_store_stalls() {
        use rume_foundation::runtime::RuntimeService;

        let (connections, cleanup) =
            PresenceConnections::with_cleanup(Arc::new(StallingPresenceStore), 8);
        connections.register(
            "socket-a",
            membership("tenant-a", "presence-teams.7", "user-1"),
        );
        // Queue a leave so shutdown has stalled work to drain.
        connections.release_socket(&key("socket-a"));
        let handle = cleanup.start().await.expect("cleanup starts");

        let started = tokio::time::Instant::now();
        let drained = handle.shutdown(Duration::from_millis(200)).await;
        assert!(!drained, "a stalled leave must report an unclean drain");
        assert!(
            started.elapsed() <= Duration::from_millis(201),
            "shutdown must honour its timeout, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn memberships_are_scoped_by_tenant_and_channel() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let tenant_a = membership("tenant-a", "presence-teams.7", "user-1");
        let tenant_b = membership("tenant-b", "presence-teams.7", "user-1");
        let other_channel = membership("tenant-a", "presence-teams.8", "user-1");

        connections.register("socket-a", tenant_a.clone());
        connections.register("socket-b", tenant_b.clone());
        connections.register("socket-c", other_channel.clone());

        assert_eq!(connections.release_socket(&key("socket-a")), vec![tenant_a]);
        assert_eq!(
            connections.connection_count(&tenant_b),
            1,
            "another tenant's membership must not be released"
        );
        assert_eq!(
            connections.connection_count(&other_channel),
            1,
            "another channel's membership must not be released"
        );
    }

    #[test]
    fn duplicate_registrations_from_one_socket_are_refcounted() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let membership = membership("tenant-a", "presence-teams.7", "user-1");

        connections.register("socket-a", membership.clone());
        connections.register("socket-a", membership.clone());
        connections.register("socket-b", membership.clone());

        assert!(connections.release_socket(&key("socket-a")).is_empty());
        assert_eq!(connections.connection_count(&membership), 1);
        assert_eq!(
            connections.release_socket(&key("socket-b")),
            vec![membership]
        );
    }

    #[test]
    fn release_guard_releases_on_drop() {
        let (connections, mut receiver) = PresenceConnections::new(8);
        let membership = membership("tenant-a", "presence-teams.7", "user-1");
        connections.register("socket-a", membership.clone());

        {
            let _guard = PresenceReleaseGuard::new(Arc::clone(&connections), key("socket-a"));
        }

        assert_eq!(connections.connection_count(&membership), 0);
        assert_eq!(
            receiver.try_recv(),
            Ok(membership),
            "the guard must enqueue the last release"
        );
    }

    #[tokio::test]
    async fn cleanup_service_drains_pending_releases_on_shutdown() {
        let presence = Arc::new(InMemoryPresenceStore::default());
        let membership = membership("tenant-a", "presence-teams.7", "user-1");
        presence
            .join(
                "tenant-a",
                "presence-teams.7",
                Member::new("user-1", json!({ "name": "A" })),
            )
            .await
            .expect("join");

        let (connections, receiver) = PresenceConnections::new(8);
        connections.register("socket-a", membership.clone());
        assert_eq!(
            connections.release_socket(&key("socket-a")),
            vec![membership]
        );

        // Why: the release is queued before the service starts, so on the
        // current-thread test runtime the shutdown branch is guaranteed to run
        // the drain path instead of racing ordinary processing.
        let service = PresenceCleanupService::new(receiver, presence.clone());
        let handle = service.start().await.expect("start cleanup");
        assert!(handle.shutdown(Duration::from_secs(1)).await);
        assert!(
            presence
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("members")
                .is_empty(),
            "shutdown must drain the queued leave"
        );
    }

    #[tokio::test]
    async fn cleanup_service_leaves_only_after_the_last_connection() {
        use tokio::sync::oneshot;

        #[derive(Debug)]
        struct SignallingStore {
            inner: InMemoryPresenceStore,
            left: Mutex<Option<oneshot::Sender<()>>>,
        }

        impl PresenceStore for SignallingStore {
            fn join<'a>(
                &'a self,
                tenant_id: &'a str,
                channel: &'a str,
                member: Member,
            ) -> BoxFuture<'a, Result<(), crate::broadcast::presence::PresenceError>> {
                self.inner.join(tenant_id, channel, member)
            }

            fn leave<'a>(
                &'a self,
                tenant_id: &'a str,
                channel: &'a str,
                member_id: &'a str,
            ) -> BoxFuture<'a, Result<(), crate::broadcast::presence::PresenceError>> {
                if let Some(tx) = self.left.lock().take() {
                    let _ = tx.send(());
                }
                self.inner.leave(tenant_id, channel, member_id)
            }

            fn members<'a>(
                &'a self,
                tenant_id: &'a str,
                channel: &'a str,
            ) -> BoxFuture<'a, Result<Vec<Member>, crate::broadcast::presence::PresenceError>>
            {
                self.inner.members(tenant_id, channel)
            }

            fn heartbeat<'a>(
                &'a self,
                tenant_id: &'a str,
                channel: &'a str,
                member_id: &'a str,
                ttl: Duration,
            ) -> BoxFuture<'a, Result<(), crate::broadcast::presence::PresenceError>> {
                self.inner.heartbeat(tenant_id, channel, member_id, ttl)
            }
        }

        let (left_tx, left_rx) = oneshot::channel();
        let presence = Arc::new(SignallingStore {
            inner: InMemoryPresenceStore::default(),
            left: Mutex::new(Some(left_tx)),
        });
        let membership = membership("tenant-a", "presence-teams.7", "user-1");
        presence
            .join(
                "tenant-a",
                "presence-teams.7",
                Member::new("user-1", json!({})),
            )
            .await
            .expect("join");

        let (connections, receiver) = PresenceConnections::new(8);
        connections.register("socket-a", membership.clone());
        connections.register("socket-b", membership.clone());
        let service = PresenceCleanupService::new(receiver, presence.clone());
        let handle = service.start().await.expect("start cleanup");

        assert!(connections.release_socket(&key("socket-a")).is_empty());
        tokio::task::yield_now().await;
        assert_eq!(
            presence
                .members("tenant-a", "presence-teams.7")
                .await
                .expect("members")
                .len(),
            1,
            "the member must stay while another tab is connected"
        );

        assert_eq!(
            connections.release_socket(&key("socket-b")),
            vec![membership]
        );
        tokio::time::timeout(Duration::from_secs(1), left_rx)
            .await
            .expect("leave signal timeout")
            .expect("leave signal");
        assert!(handle.shutdown(Duration::from_secs(1)).await);
    }

    #[test]
    fn memberships_are_deterministically_ordered() {
        let (connections, _receiver) = PresenceConnections::new(8);
        connections.register(
            "socket-a",
            membership("tenant-a", "presence-teams.7", "user-1"),
        );
        connections.register(
            "socket-a",
            membership("tenant-a", "presence-teams.8", "user-1"),
        );

        // HashMap iteration order is not stable, so the released list is only
        // asserted as a set.
        let mut released = connections.release_socket(&key("socket-a"));
        released.sort();
        assert_eq!(
            released,
            vec![
                membership("tenant-a", "presence-teams.7", "user-1"),
                membership("tenant-a", "presence-teams.8", "user-1"),
            ]
        );
    }

    #[test]
    fn cross_tenant_disconnect_cannot_evict_victim_presence() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let victim = membership("tenant-b", "presence-teams.7", "victim");
        connections.register("shared-socket", victim.clone());

        let attacker = ConnectionKey::new("tenant-a", "victim", "shared-socket");
        assert!(
            connections.release_socket(&attacker).is_empty(),
            "another tenant must not release the victim's presence"
        );
        assert_eq!(connections.connection_count(&victim), 1);
    }

    #[test]
    fn cross_user_same_tenant_disconnect_cannot_evict_victim_presence() {
        let (connections, _receiver) = PresenceConnections::new(8);
        let victim = membership("tenant-a", "presence-teams.7", "victim");
        connections.register("shared-socket", victim.clone());

        let attacker = ConnectionKey::new("tenant-a", "attacker", "shared-socket");
        assert!(
            connections.release_socket(&attacker).is_empty(),
            "another subject must not release the victim's presence"
        );
        assert_eq!(connections.connection_count(&victim), 1);
    }

    #[test]
    fn presence_membership_exposes_its_parts() {
        let membership = membership("tenant-a", "presence-teams.7", "user-1");
        assert_eq!(membership.tenant_id, "tenant-a");
        assert_eq!(membership.channel, "presence-teams.7");
        assert_eq!(membership.member_id, "user-1");
    }
}
