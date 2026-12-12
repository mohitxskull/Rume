//! Production PostgreSQL-backed distributed locking and leader election using SQLx.

use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

/// Safety horizon before expired coordination rows are pruned.
///
/// Released locks and resigned leaders keep `expires_at = 0` tombstones and
/// are never pruned, so this only bounds rows that genuinely expired.
pub const DEFAULT_COORDINATION_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

use sqlx::{PgPool, Row};

use crate::coordination::error::CoordinationError;
use crate::coordination::leader::{LeaderElector, LeaderLease};
use crate::coordination::lock::{
    CoordinationFuture, DistributedLock, LockGuard, checked_lease_deadline,
    conservative_lease_deadline,
};
use crate::persistence::postgres::PostgresBackend;

const LOCKS_SCHEMA: &str = include_str!("../../sql/postgres/locks_schema.sql");
const LEADER_SCHEMA: &str = include_str!("../../sql/postgres/leader_schema.sql");
const LOCK_ACQUIRE_SQL: &str = include_str!("../../sql/postgres/lock_acquire.sql");
const LOCK_RENEW_SQL: &str = include_str!("../../sql/postgres/lock_renew.sql");
const LEADER_ACQUIRE_SQL: &str = include_str!("../../sql/postgres/leader_acquire.sql");
const LEADER_RENEW_SQL: &str = include_str!("../../sql/postgres/leader_renew.sql");

// Per-operation coordination SQL, externalized from inline string literals.
const COORD_PRUNE_LOCKS_SQL: &str = include_str!("../../sql/postgres/coordination_prune_locks.sql");
const COORD_RELEASE_LOCK_SQL: &str =
    include_str!("../../sql/postgres/coordination_release_lock.sql");
const COORD_PRUNE_LEADERS_SQL: &str =
    include_str!("../../sql/postgres/coordination_prune_leaders.sql");
const COORD_GET_LEADER_SQL: &str = include_str!("../../sql/postgres/coordination_get_leader.sql");
const COORD_RESIGN_LEADER_SQL: &str =
    include_str!("../../sql/postgres/coordination_resign_leader.sql");

/// PostgreSQL-backed implementation of [`DistributedLock`].
#[derive(Clone)]
pub struct PostgresDistributedLock {
    pool: PgPool,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Debug for PostgresDistributedLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresDistributedLock").finish()
    }
}

impl PostgresDistributedLock {
    /// Schema DDL for distributed lock storage and fencing token sequence.
    pub const SCHEMA: &'static str = LOCKS_SCHEMA;

    /// Creates a new distributed lock service from a `PgPool`.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for local lease deadlines.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Creates a lock service from a [`PostgresBackend`].
    pub fn from_backend(backend: &PostgresBackend) -> Self {
        Self {
            pool: backend.pool().clone(),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Prunes locks that expired beyond the default retention horizon.
    pub async fn prune_expired(&self) -> Result<usize, CoordinationError> {
        self.prune_expired_with_retention(DEFAULT_COORDINATION_RETENTION)
            .await
    }

    /// Prunes locks that expired more than `retention` ago.
    ///
    /// Released rows keep `expires_at = 0` as fencing-token tombstones and are
    /// never pruned; the horizon keeps recently active rows available for
    /// delayed renew/resign calls.
    pub async fn prune_expired_with_retention(
        &self,
        retention: Duration,
    ) -> Result<usize, CoordinationError> {
        let retention_ms = i64::try_from(retention.as_millis()).unwrap_or(i64::MAX);
        let res = sqlx::query(COORD_PRUNE_LOCKS_SQL)
            .bind(retention_ms)
            .execute(&self.pool)
            .await
            .map_err(|e| CoordinationError::Backend(e.to_string()))?;
        Ok(res.rows_affected() as usize)
    }
}

impl DistributedLock for PostgresDistributedLock {
    fn acquire<'a>(
        &'a self,
        resource: &'a str,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LockGuard>> {
        let res = resource.to_string();
        Box::pin(async move {
            // Why: Compute the conservative deadline before dispatching `LOCK_ACQUIRE_SQL`
            // so pool checkout and query RTT count against the local lease deadline (`RC-01`).
            let (ttl_ms, deadline) = conservative_lease_deadline(ttl, &*self.clock);
            let ttl_ms = i64::try_from(ttl_ms).unwrap_or(i64::MAX);
            let lease_id = rume_foundation::id::uuid_v4().to_string();

            let row = sqlx::query(LOCK_ACQUIRE_SQL)
                .bind(&res)
                .bind(&lease_id)
                .bind(ttl_ms)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if let Some(r) = row {
                let fencing_token: i64 = r
                    .try_get(0)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                Ok(Some(LockGuard {
                    resource: res,
                    lease_id,
                    fencing_token: fencing_token as u64,
                    expires_at: Some(deadline),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn renew<'a>(&'a self, guard: &'a mut LockGuard, ttl: Duration) -> CoordinationFuture<'a, ()> {
        Box::pin(async move {
            // Why: Compute the conservative deadline before dispatching `LOCK_RENEW_SQL` so
            // network/scheduling delay counts against the local lease, and only advance
            // `guard.expires_at` monotonically on confirmed extension (never shortening an
            // existing longer deadline).
            let (ttl_ms, candidate_deadline) = conservative_lease_deadline(ttl, &*self.clock);
            let ttl_ms = i64::try_from(ttl_ms).unwrap_or(i64::MAX);

            let res = sqlx::query(LOCK_RENEW_SQL)
                .bind(ttl_ms)
                .bind(&guard.resource)
                .bind(&guard.lease_id)
                .execute(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if res.rows_affected() == 0 {
                Err(CoordinationError::LockExpired {
                    resource: guard.resource.clone(),
                })
            } else {
                guard.advance_expires_at(candidate_deadline);
                Ok(())
            }
        })
    }

    fn release<'a>(&'a self, guard: LockGuard) -> CoordinationFuture<'a, bool> {
        Box::pin(async move {
            let stmt = COORD_RELEASE_LOCK_SQL;
            let res = sqlx::query(stmt)
                .bind(&guard.resource)
                .bind(&guard.lease_id)
                .execute(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            Ok(res.rows_affected() > 0)
        })
    }
}

/// PostgreSQL-backed implementation of [`LeaderElector`].
#[derive(Clone)]
pub struct PostgresLeaderElector {
    pool: PgPool,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Debug for PostgresLeaderElector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresLeaderElector").finish()
    }
}

impl PostgresLeaderElector {
    /// Schema DDL for leader election storage and term sequence.
    pub const SCHEMA: &'static str = LEADER_SCHEMA;

    /// Creates a new leader election service from a `PgPool`.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for local lease deadlines.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Creates a leader election service from a [`PostgresBackend`].
    pub fn from_backend(backend: &PostgresBackend) -> Self {
        Self {
            pool: backend.pool().clone(),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Prunes leader leases that expired beyond the default retention horizon.
    pub async fn prune_expired(&self) -> Result<usize, CoordinationError> {
        self.prune_expired_with_retention(DEFAULT_COORDINATION_RETENTION)
            .await
    }

    /// Prunes leader leases that expired more than `retention` ago.
    ///
    /// Resigned rows keep `expires_at = 0` as term tombstones and are never
    /// pruned.
    pub async fn prune_expired_with_retention(
        &self,
        retention: Duration,
    ) -> Result<usize, CoordinationError> {
        let retention_ms = i64::try_from(retention.as_millis()).unwrap_or(i64::MAX);
        let res = sqlx::query(COORD_PRUNE_LEADERS_SQL)
            .bind(retention_ms)
            .execute(&self.pool)
            .await
            .map_err(|e| CoordinationError::Backend(e.to_string()))?;
        Ok(res.rows_affected() as usize)
    }
}

impl LeaderElector for PostgresLeaderElector {
    fn try_acquire<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LeaderLease>> {
        let r = role.to_string();
        let cid = candidate_id.to_string();
        Box::pin(async move {
            // Why: Compute the conservative deadline before dispatching `LEADER_ACQUIRE_SQL`
            // so pool checkout and query RTT count against the local leader lease (`RC-01`).
            let (ttl_ms, deadline) = conservative_lease_deadline(ttl, &*self.clock);
            let ttl_ms = i64::try_from(ttl_ms).unwrap_or(i64::MAX);

            let row = sqlx::query(LEADER_ACQUIRE_SQL)
                .bind(&r)
                .bind(&cid)
                .bind(ttl_ms)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if let Some(row_data) = row {
                let term: i64 = row_data
                    .try_get(0)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                Ok(Some(LeaderLease {
                    role: r,
                    candidate_id: cid,
                    term: term as u64,
                    expires_at: Some(deadline),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn renew<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        term: u64,
        ttl: Duration,
    ) -> CoordinationFuture<'a, Option<LeaderLease>> {
        let r = role.to_string();
        let cid = candidate_id.to_string();
        let term = i64::try_from(term).unwrap_or(i64::MAX);
        Box::pin(async move {
            // Why: Capture `pre_rtt` before dispatching `LEADER_RENEW_SQL` (`RC-01`) and read the
            // retained `remaining_ms` from `RETURNING term, remaining_ms` so `expires_at` reflects
            // the monotonic `GREATEST(expires_at, now + $1)` lease without post-RTT inflation.
            let pre_rtt = rume_foundation::time::monotonic_now();
            let (ttl_ms, _) = conservative_lease_deadline(ttl, &*self.clock);
            let ttl_ms = i64::try_from(ttl_ms).unwrap_or(i64::MAX);

            let row = sqlx::query(LEADER_RENEW_SQL)
                .bind(ttl_ms)
                .bind(&r)
                .bind(&cid)
                .bind(term)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if let Some(row_data) = row {
                let term: i64 = row_data
                    .try_get(0)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                let remaining_ms: i64 = row_data
                    .try_get(1)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                let effective_ms = u64::try_from(remaining_ms.max(1)).unwrap_or(u64::MAX);
                let deadline = checked_lease_deadline(pre_rtt, Duration::from_millis(effective_ms));
                Ok(Some(LeaderLease {
                    role: r,
                    candidate_id: cid,
                    term: term as u64,
                    expires_at: Some(deadline),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn get_leader<'a>(&'a self, role: &'a str) -> CoordinationFuture<'a, Option<LeaderLease>> {
        let r = role.to_string();
        Box::pin(async move {
            let stmt = COORD_GET_LEADER_SQL;
            let row = sqlx::query(stmt)
                .bind(&r)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            if let Some(row_data) = row {
                let role: String = row_data
                    .try_get(0)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                let candidate_id: String = row_data
                    .try_get(1)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                let term: i64 = row_data
                    .try_get(2)
                    .map_err(|e| CoordinationError::Backend(e.to_string()))?;
                Ok(Some(LeaderLease {
                    role,
                    candidate_id,
                    term: term as u64,
                    expires_at: None,
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn resign<'a>(
        &'a self,
        role: &'a str,
        candidate_id: &'a str,
        term: u64,
    ) -> CoordinationFuture<'a, bool> {
        let r = role.to_string();
        let cid = candidate_id.to_string();
        let term = i64::try_from(term).unwrap_or(i64::MAX);
        Box::pin(async move {
            let stmt = COORD_RESIGN_LEADER_SQL;
            let res = sqlx::query(stmt)
                .bind(&r)
                .bind(&cid)
                .bind(term)
                .execute(&self.pool)
                .await
                .map_err(|e| CoordinationError::Backend(e.to_string()))?;

            Ok(res.rows_affected() > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_acquire_sql_enforces_monotonic_fencing_token_and_term() {
        assert!(
            LOCK_ACQUIRE_SQL
                .contains("GREATEST(EXCLUDED.fencing_token, rume_locks.fencing_token + 1)"),
            "lock_acquire.sql must guard against non-monotonic fencing tokens: {LOCK_ACQUIRE_SQL}"
        );
        assert!(
            LEADER_ACQUIRE_SQL.contains("GREATEST(EXCLUDED.term, rume_leaders.term + 1)"),
            "leader_acquire.sql must guard against non-monotonic leader terms: {LEADER_ACQUIRE_SQL}"
        );
    }
}
