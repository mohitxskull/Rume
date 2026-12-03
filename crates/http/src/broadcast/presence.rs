//! Presence tracking for presence channels.
//!
//! A [`PresenceStore`] tracks the members of a presence channel with a
//! time-to-live. Members expire unless the connection keeps them alive with
//! [`PresenceStore::heartbeat`], so a dropped connection eventually disappears
//! without a background sweeper.
//!
//! Every operation takes an explicit `tenant_id`: presence channels are always
//! interpreted inside an authenticated tenant, and members must never leak
//! across tenants even when two tenants use the same channel name.
//!
//! Time is read through [`rume_foundation::time`], so tests scope a
//! [`TestClock`](rume_foundation::time::TestClock) and advance it instead of
//! sleeping.

use std::collections::HashMap;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use parking_lot::RwLock;
use rume_foundation::error::AppError;
use rume_messaging::events::BoxFuture;
use thiserror::Error;

use crate::broadcast::channel::{Channel, ChannelKind};
use crate::broadcast::registry::Member;
use crate::realtime::hub::RealtimeHub;

/// Default presence time-to-live used by [`InMemoryPresenceStore::default`].
pub const DEFAULT_PRESENCE_TTL: Duration = Duration::from_secs(60);

/// Errors returned by presence stores and presence broadcasts.
///
/// Backend failures are collapsed into [`PresenceError::Backend`] and
/// [`PresenceError::Unavailable`]; raw transport errors are logged server-side
/// and never carried in this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PresenceError {
    /// The tenant identifier is empty or contains reserved characters.
    #[error("invalid tenant identifier")]
    InvalidTenant,
    /// The channel is not a valid presence channel wire name.
    #[error("invalid presence channel")]
    InvalidChannel,
    /// The member is not joined (or already expired), so it cannot heartbeat.
    #[error("presence member is not joined")]
    NotJoined,
    /// No presence store is configured or the store is shutting down.
    #[error("presence store is unavailable")]
    Unavailable,
    /// A backend operation failed.
    #[error("presence store operation failed")]
    Backend,
}

impl IntoResponse for PresenceError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidTenant | Self::InvalidChannel | Self::NotJoined => {
                AppError::bad_request(self.to_string()).into_response()
            }
            Self::Unavailable => AppError::Public {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "PRESENCE_UNAVAILABLE",
                message: "presence is temporarily unavailable".to_string(),
            }
            .into_response(),
            Self::Backend => AppError::internal("presence operation failed").into_response(),
        }
    }
}

/// Tracks presence members for a channel with heartbeat-based expiry.
///
/// `channel` is always the **wire name** of a presence channel, e.g.
/// `presence-teams.7`. Implementations must scope entries by both `tenant_id`
/// and `channel`.
pub trait PresenceStore: Send + Sync + 'static {
    /// Joins `member` to the presence channel, starting its TTL.
    fn join<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member: Member,
    ) -> BoxFuture<'a, Result<(), PresenceError>>;

    /// Removes `member_id` from the presence channel (idempotent).
    fn leave<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PresenceError>>;

    /// Returns the unexpired members of the presence channel, ordered by ID.
    fn members<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Member>, PresenceError>>;

    /// Extends the TTL of a joined member.
    fn heartbeat<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), PresenceError>>;
}

#[derive(Debug)]
struct PresenceEntry {
    member: Member,
    expires_at_ms: i64,
}

/// Single-instance in-memory [`PresenceStore`] with lazy expiry.
///
/// Expired members are pruned when a channel is read or heartbeats, and by
/// [`InMemoryPresenceStore::purge_expired`]. No background task is needed.
#[derive(Debug)]
pub struct InMemoryPresenceStore {
    default_ttl: Duration,
    channels: RwLock<HashMap<(String, String), HashMap<String, PresenceEntry>>>,
}

impl Default for InMemoryPresenceStore {
    fn default() -> Self {
        Self::new(DEFAULT_PRESENCE_TTL)
    }
}

impl InMemoryPresenceStore {
    /// Creates a store whose [`PresenceStore::join`] entries live for `default_ttl`.
    pub fn new(default_ttl: Duration) -> Self {
        Self {
            default_ttl,
            channels: RwLock::new(HashMap::new()),
        }
    }

    /// Returns the TTL applied by [`PresenceStore::join`].
    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    /// Joins a member with an explicit TTL instead of the store default.
    pub async fn join_with_ttl(
        &self,
        tenant_id: &str,
        channel: &str,
        member: Member,
        ttl: Duration,
    ) -> Result<(), PresenceError> {
        let key = presence_key(tenant_id, channel)?;
        let expires_at_ms = expiry_ms(ttl);
        self.channels.write().entry(key).or_default().insert(
            member.id.clone(),
            PresenceEntry {
                member,
                expires_at_ms,
            },
        );
        Ok(())
    }

    /// Prunes every expired member and returns how many were removed.
    pub fn purge_expired(&self) -> usize {
        let now = now_ms();
        let mut channels = self.channels.write();
        let mut removed = 0usize;
        channels.retain(|_, entries| {
            let before = entries.len();
            entries.retain(|_, entry| entry.expires_at_ms > now);
            removed += before - entries.len();
            !entries.is_empty()
        });
        removed
    }
}

impl PresenceStore for InMemoryPresenceStore {
    fn join<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member: Member,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            self.join_with_ttl(tenant_id, channel, member, self.default_ttl)
                .await
        })
    }

    fn leave<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let key = presence_key(tenant_id, channel)?;
            let mut channels = self.channels.write();
            if let Some(entries) = channels.get_mut(&key) {
                entries.remove(member_id);
                if entries.is_empty() {
                    channels.remove(&key);
                }
            }
            Ok(())
        })
    }

    fn members<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Member>, PresenceError>> {
        Box::pin(async move {
            let key = presence_key(tenant_id, channel)?;
            let now = now_ms();
            let mut channels = self.channels.write();
            let (mut members, empty) = match channels.get_mut(&key) {
                Some(entries) => {
                    entries.retain(|_, entry| entry.expires_at_ms > now);
                    let members = entries.values().map(|entry| entry.member.clone()).collect();
                    (members, entries.is_empty())
                }
                None => (Vec::new(), false),
            };
            if empty {
                channels.remove(&key);
            }
            // Why: deterministic output keeps presence snapshots stable across
            // instances and makes multi-instance reconciliation testable.
            members.sort_by(|a: &Member, b: &Member| a.id.cmp(&b.id));
            Ok(members)
        })
    }

    fn heartbeat<'a>(
        &'a self,
        tenant_id: &'a str,
        channel: &'a str,
        member_id: &'a str,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<(), PresenceError>> {
        Box::pin(async move {
            let key = presence_key(tenant_id, channel)?;
            let now = now_ms();
            let expires_at_ms = expiry_ms(ttl);
            let mut channels = self.channels.write();
            let Some(entries) = channels.get_mut(&key) else {
                return Err(PresenceError::NotJoined);
            };
            match entries.get_mut(member_id) {
                Some(entry) if entry.expires_at_ms > now => {
                    entry.expires_at_ms = expires_at_ms;
                    Ok(())
                }
                _ => {
                    entries.remove(member_id);
                    let empty = entries.is_empty();
                    if empty {
                        channels.remove(&key);
                    }
                    Err(PresenceError::NotJoined)
                }
            }
        })
    }
}

fn now_ms() -> i64 {
    rume_foundation::time::now().timestamp_millis()
}

fn expiry_ms(ttl: Duration) -> i64 {
    let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
    now_ms().saturating_add(ttl_ms)
}

fn presence_key(tenant_id: &str, channel: &str) -> Result<(String, String), PresenceError> {
    RealtimeHub::validate_segment("tenant_id", tenant_id)
        .map_err(|_| PresenceError::InvalidTenant)?;
    let channel = Channel::parse_wire_name(channel).map_err(|_| PresenceError::InvalidChannel)?;
    if channel.kind() != ChannelKind::Presence {
        return Err(PresenceError::InvalidChannel);
    }
    Ok((tenant_id.to_string(), channel.wire_name()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rume_foundation::time::{TestClock, scope};
    use serde_json::json;

    use super::*;

    fn test_clock() -> Arc<TestClock> {
        Arc::new(TestClock::frozen_at(rume_foundation::time::now()))
    }

    #[tokio::test]
    async fn members_are_scoped_per_tenant_and_channel() {
        let store = InMemoryPresenceStore::default();
        store
            .join(
                "acme",
                "presence-teams.7",
                Member::new("user-1", json!({ "name": "A" })),
            )
            .await
            .expect("join acme");
        store
            .join(
                "other",
                "presence-teams.7",
                Member::new("user-2", json!({ "name": "B" })),
            )
            .await
            .expect("join other tenant");
        store
            .join("acme", "presence-teams.8", Member::new("user-3", json!({})))
            .await
            .expect("join other channel");

        assert_eq!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-1", json!({ "name": "A" }))]
        );
        assert_eq!(
            store
                .members("other", "presence-teams.7")
                .await
                .expect("members"),
            vec![Member::new("user-2", json!({ "name": "B" }))]
        );
        assert_eq!(
            store
                .members("acme", "presence-teams.8")
                .await
                .expect("members"),
            vec![Member::new("user-3", json!({}))]
        );
    }

    #[tokio::test]
    async fn members_expire_after_their_ttl() {
        let clock = test_clock();
        let store = InMemoryPresenceStore::new(Duration::from_secs(30));

        scope(clock.clone(), async {
            store
                .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
                .await
                .expect("join");
            assert_eq!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .len(),
                1
            );

            clock.advance(Duration::from_secs(29));
            assert_eq!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .len(),
                1,
                "a member is alive until its TTL elapses"
            );

            clock.advance(Duration::from_secs(2));
            assert!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .is_empty(),
                "a member must expire once the clock passes its TTL"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn heartbeat_extends_expiry_and_rejects_expired_members() {
        let clock = test_clock();
        let store = InMemoryPresenceStore::new(Duration::from_secs(30));

        scope(clock.clone(), async {
            store
                .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
                .await
                .expect("join");

            clock.advance(Duration::from_secs(20));
            store
                .heartbeat(
                    "acme",
                    "presence-teams.7",
                    "user-1",
                    Duration::from_secs(30),
                )
                .await
                .expect("heartbeat");

            clock.advance(Duration::from_secs(20));
            assert_eq!(
                store
                    .members("acme", "presence-teams.7")
                    .await
                    .expect("members")
                    .len(),
                1,
                "heartbeat must extend the member beyond the original TTL"
            );

            clock.advance(Duration::from_secs(11));
            assert_eq!(
                store
                    .heartbeat(
                        "acme",
                        "presence-teams.7",
                        "user-1",
                        Duration::from_secs(30),
                    )
                    .await,
                Err(PresenceError::NotJoined)
            );
        })
        .await;
    }

    #[tokio::test]
    async fn leave_is_idempotent_and_purges_empty_channels() {
        let store = InMemoryPresenceStore::default();
        store
            .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
            .await
            .expect("join");
        store
            .leave("acme", "presence-teams.7", "user-1")
            .await
            .expect("leave");
        store
            .leave("acme", "presence-teams.7", "user-1")
            .await
            .expect("idempotent leave");
        assert!(
            store
                .members("acme", "presence-teams.7")
                .await
                .expect("members")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn purge_expired_reports_removed_members() {
        let clock = test_clock();
        let store = InMemoryPresenceStore::new(Duration::from_secs(5));

        scope(clock.clone(), async {
            store
                .join("acme", "presence-teams.7", Member::new("user-1", json!({})))
                .await
                .expect("join");
            clock.advance(Duration::from_secs(6));
            assert_eq!(store.purge_expired(), 1);
            assert_eq!(store.purge_expired(), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn rejects_invalid_tenant_and_non_presence_channels() {
        let store = InMemoryPresenceStore::default();
        let member = Member::new("user-1", json!({}));

        assert_eq!(
            store
                .join("bad:tenant", "presence-teams.7", member.clone())
                .await,
            Err(PresenceError::InvalidTenant)
        );
        assert_eq!(
            store.join("acme", "private-teams.7", member.clone()).await,
            Err(PresenceError::InvalidChannel)
        );
        assert_eq!(
            store.join("acme", "teams.7", member).await,
            Err(PresenceError::InvalidChannel)
        );
    }
}
