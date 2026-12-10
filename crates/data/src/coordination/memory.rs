//! Deterministic, process-local [`LeaderElector`] for tests and simulations.
//!
//! Mirrors the fencing contract of the Redis/Postgres backends without any
//! I/O, so leader-election invariants can be exercised under a seeded
//! simulation or a scoped [`TestClock`](rume_foundation::time::TestClock):
//!
//! - terms come from a per-role counter that persists across expiry and
//!   resignation, so a term is never reused;
//! - `renew`/`resign` only succeed for the current candidate *and* term;
//! - an expired lease is treated as absent.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use rume_foundation::time::{MonotonicInstant, monotonic_now};

use crate::coordination::leader::{LeaderElector, LeaderLease};
use crate::coordination::lock::CoordinationFuture;

#[derive(Debug, Default)]
struct RoleState {
    /// Last term ever issued for this role; never decreases, even after the
    /// lease expires or its holder resigns.
    last_term: u64,
    leader: Option<LeaderLease>,
}

/// In-memory implementation of [`LeaderElector`].
///
/// Used by tests and deterministic simulations that need real lease/fencing
/// semantics without a Redis or Postgres server.
#[derive(Debug, Default)]
pub struct InMemoryLeaderElector {
    roles: Mutex<BTreeMap<String, RoleState>>,
}

impl InMemoryLeaderElector {
    /// Creates an empty elector.
    pub fn new() -> Self {
        Self::default()
    }

    fn is_active(lease: &LeaderLease, now: MonotonicInstant) -> bool {
        lease.expires_at.is_none_or(|expires| now < expires)
    }

    fn deadline(now: MonotonicInstant, ttl: Duration) -> MonotonicInstant {
        now.checked_add(ttl).unwrap_or(now)
    }
}

impl LeaderElector for InMemoryLeaderElector {
    fn try_acquire<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LeaderLease>> {
        Box::pin(async move {
            let now = monotonic_now();
            let mut roles = self
                .roles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let state = roles.entry(role.to_string()).or_default();
            if state
                .leader
                .as_ref()
                .is_some_and(|lease| Self::is_active(lease, now))
            {
                return Ok(None);
            }
            state.last_term = state.last_term.saturating_add(1);
            let lease = LeaderLease::new(role, candidate_id, state.last_term)
                .with_expires_at(Self::deadline(now, ttl));
            state.leader = Some(lease.clone());
            Ok(Some(lease))
        })
    }

    fn renew<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        term: u64,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LeaderLease>> {
        Box::pin(async move {
            let now = monotonic_now();
            let mut roles = self
                .roles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let Some(state) = roles.get_mut(role) else {
                return Ok(None);
            };
            let Some(leader) = state.leader.as_mut() else {
                return Ok(None);
            };
            if !Self::is_active(leader, now)
                || leader.candidate_id != candidate_id
                || leader.term != term
            {
                return Ok(None);
            }
            // Monotonic extension: never shorten a longer remaining lease.
            let remaining = leader
                .expires_at
                .and_then(|expires| expires.checked_duration_since(now))
                .unwrap_or_default();
            let effective = remaining.max(ttl);
            leader.expires_at = Some(Self::deadline(now, effective));
            Ok(Some(leader.clone()))
        })
    }

    fn get_leader<'a>(&'a self, role: &'a str) -> CoordinationFuture<'a, Option<LeaderLease>> {
        Box::pin(async move {
            let now = monotonic_now();
            let roles = self
                .roles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            Ok(roles
                .get(role)
                .and_then(|state| state.leader.as_ref())
                .filter(|lease| Self::is_active(lease, now))
                .cloned())
        })
    }

    fn resign<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        term: u64,
    ) -> CoordinationFuture<'a, bool> {
        Box::pin(async move {
            let now = monotonic_now();
            let mut roles = self
                .roles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let Some(state) = roles.get_mut(role) else {
                return Ok(false);
            };
            // Why require an active lease: an expired lease is already absent
            // from `get_leader`, so resigning it must report the same "not held".
            let matches = state.leader.as_ref().is_some_and(|leader| {
                Self::is_active(leader, now)
                    && leader.candidate_id == candidate_id
                    && leader.term == term
            });
            if matches {
                state.leader = None;
            }
            Ok(matches)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::DateTime;
    use rume_foundation::time::{TestClock, scope};

    use super::*;

    fn clock() -> Arc<TestClock> {
        Arc::new(TestClock::frozen_at(
            DateTime::from_timestamp(0, 0).expect("epoch"),
        ))
    }

    #[tokio::test]
    async fn terms_are_never_reused_after_resign() {
        let clock = clock();
        scope(clock.clone(), async {
            let elector = InMemoryLeaderElector::new();
            let first = elector
                .try_acquire("role", "a", Duration::from_secs(5))
                .await
                .expect("acquire")
                .expect("first leader");
            assert_eq!(first.term, 1);
            assert!(
                elector
                    .resign("role", "a", first.term)
                    .await
                    .expect("resign")
            );

            // A fresh election after a voluntary resignation must not reuse term 1.
            let second = elector
                .try_acquire("role", "b", Duration::from_secs(5))
                .await
                .expect("acquire")
                .expect("second leader");
            assert_eq!(second.term, 2);

            // A stale resign for the old term must not evict the new leader.
            assert!(
                !elector
                    .resign("role", "a", first.term)
                    .await
                    .expect("stale resign")
            );
            let current = elector
                .get_leader("role")
                .await
                .expect("get leader")
                .expect("leader still present");
            assert_eq!(current.candidate_id, "b");
            assert_eq!(current.term, 2);
        })
        .await;
    }

    #[tokio::test]
    async fn expired_lease_allows_takeover_with_higher_term() {
        let clock = clock();
        scope(clock.clone(), async {
            let elector = InMemoryLeaderElector::new();
            let old = elector
                .try_acquire("role", "a", Duration::from_secs(5))
                .await
                .expect("acquire")
                .expect("leader");
            clock.advance(Duration::from_secs(6));
            let new = elector
                .try_acquire("role", "b", Duration::from_secs(5))
                .await
                .expect("acquire")
                .expect("takeover");
            assert!(new.term > old.term, "{} must fence {}", new.term, old.term);
            // The expired holder can no longer renew or resign the new term.
            assert!(
                elector
                    .renew("role", "a", old.term, Duration::from_secs(5))
                    .await
                    .expect("renew")
                    .is_none()
            );
            assert!(!elector.resign("role", "a", old.term).await.expect("resign"));
        })
        .await;
    }

    #[tokio::test]
    async fn renew_is_term_fenced_and_never_shortens_the_lease() {
        let clock = clock();
        scope(clock.clone(), async {
            let elector = InMemoryLeaderElector::new();
            let lease = elector
                .try_acquire("role", "a", Duration::from_secs(5))
                .await
                .expect("acquire")
                .expect("leader");

            // Wrong term is rejected even for the current candidate.
            assert!(
                elector
                    .renew("role", "a", lease.term + 1, Duration::from_secs(5))
                    .await
                    .expect("renew")
                    .is_none()
            );

            clock.advance(Duration::from_secs(4));
            // A shorter requested TTL must not shorten the remaining second.
            let renewed = elector
                .renew("role", "a", lease.term, Duration::from_millis(10))
                .await
                .expect("renew")
                .expect("renewed");
            let remaining = renewed
                .expires_at
                .expect("deadline")
                .checked_duration_since(clock.monotonic_now())
                .expect("future deadline");
            assert!(remaining >= Duration::from_secs(1));
        })
        .await;
    }
}
