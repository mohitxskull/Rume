//! Read/write replica pool routing with health-aware round-robin and RYOW fallback.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use crate::sync_compat::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use rume_foundation::health::{HealthCheck, HealthCheckResult, HealthStatus};
use rume_foundation::time::{Clock, MonotonicInstant, SystemClock};

use crate::persistence::backend::{DatabaseBackend, DbValue};
use crate::persistence::error::PersistenceError;
use crate::persistence::pool::{DatabasePool, PoolStatus};
use crate::persistence::row::{DbRow, FromRow};

/// Configuration for [`ReadWritePool`] read routing and read-your-own-writes behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadWriteConfig {
    /// Duration after a write during which reads route to the primary pool to ensure
    /// read-your-own-writes (RYOW) consistency.
    pub ryow_window: Duration,
    /// Whether closed/unhealthy replicas should be skipped during round-robin selection.
    pub skip_unhealthy_replicas: bool,
    /// How long a replica that failed a read and a health probe stays out of rotation before
    /// it is probed again (by the next read or an explicit [`ReadWritePool::probe_replicas`]).
    pub replica_probe_interval: Duration,
}

impl Default for ReadWriteConfig {
    fn default() -> Self {
        Self {
            ryow_window: Duration::from_secs(2),
            skip_unhealthy_replicas: true,
            replica_probe_interval: Duration::from_secs(30),
        }
    }
}

impl ReadWriteConfig {
    /// Sets the read-your-own-writes fallback window.
    pub fn with_ryow_window(mut self, ryow_window: Duration) -> Self {
        self.ryow_window = ryow_window;
        self
    }

    /// Sets whether closed/unhealthy replicas are skipped during read routing.
    pub fn with_skip_unhealthy_replicas(mut self, skip_unhealthy_replicas: bool) -> Self {
        self.skip_unhealthy_replicas = skip_unhealthy_replicas;
        self
    }

    /// Sets how long a failed replica stays out of rotation before it is probed again.
    pub fn with_replica_probe_interval(mut self, replica_probe_interval: Duration) -> Self {
        self.replica_probe_interval = replica_probe_interval;
        self
    }
}

/// Snapshot of primary and replica pool statuses for a [`ReadWritePool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadWritePoolStatus {
    /// Status of the primary (read/write) pool.
    pub primary: PoolStatus,
    /// Status of each configured replica pool in registration order.
    pub replicas: Vec<PoolStatus>,
    /// Number of replicas that are currently open/healthy.
    pub healthy_replicas: usize,
    /// Whether reads are currently pinned to primary due to a recent write.
    pub within_ryow_window: bool,
}

/// Token used by the token-less convenience methods (`record_write`, `read_pool`, ...).
const GLOBAL_RYOW_TOKEN: &str = "";

/// Per-caller-token last-write timestamps backing read-your-own-writes routing.
#[derive(Debug, Default)]
struct RyowTracker {
    // Why: 0 encodes "no write recorded yet" while any recorded write stores
    // `elapsed_nanos + 1`. This avoids an `Instant::now()` colliding with 0ns at pool
    // creation and keeps the timestamps monotonically non-decreasing.
    writes: Mutex<HashMap<Box<str>, u64>>,
}

/// Health state of one replica, used to keep a dead replica out of rotation temporarily.
#[derive(Debug)]
struct ReplicaHealth {
    // 0 means healthy; otherwise `elapsed_nanos_of_next_probe + 1`.
    unhealthy_until_plus_one: AtomicU64,
}

impl Default for ReplicaHealth {
    fn default() -> Self {
        Self {
            // Why not `derive(Default)`: under `--cfg rume_loom` the atomic is
            // loom's instrumented type, which is only constructed explicitly.
            unhealthy_until_plus_one: AtomicU64::new(0),
        }
    }
}

/// Connection pool router that sends writes to a primary pool and round-robins reads
/// across healthy replica pools, falling back to primary when no healthy replicas are
/// available or within the configured read-your-own-writes (`ryow_window`) period.
#[derive(Debug)]
pub struct ReadWritePool<B: DatabaseBackend> {
    primary: DatabasePool<B>,
    replicas: Vec<DatabasePool<B>>,
    config: ReadWriteConfig,
    next_replica: Arc<AtomicUsize>,
    created_at: MonotonicInstant,
    clock: Arc<dyn Clock>,
    ryow: Arc<RyowTracker>,
    replica_health: Arc<Vec<ReplicaHealth>>,
}

impl<B: DatabaseBackend> Clone for ReadWritePool<B> {
    fn clone(&self) -> Self {
        Self {
            primary: self.primary.clone(),
            replicas: self.replicas.clone(),
            config: self.config.clone(),
            next_replica: Arc::clone(&self.next_replica),
            created_at: self.created_at,
            clock: Arc::clone(&self.clock),
            ryow: Arc::clone(&self.ryow),
            replica_health: Arc::clone(&self.replica_health),
        }
    }
}

impl<B: DatabaseBackend> ReadWritePool<B> {
    /// Creates a new [`ReadWritePool`] with a primary pool, zero or more replicas, and config.
    ///
    /// The pool uses the system clock; call [`ReadWritePool::with_clock`] to
    /// inject a test clock explicitly.
    pub fn new(
        primary: DatabasePool<B>,
        replicas: Vec<DatabasePool<B>>,
        config: ReadWriteConfig,
    ) -> Self {
        Self::with_clock(primary, replicas, config, Arc::new(SystemClock))
    }

    /// Creates a [`ReadWritePool`] driven by `clock`.
    ///
    /// Injecting the clock makes the read-your-writes window deterministic in
    /// tests instead of depending on wall-clock sleeps.
    pub fn with_clock(
        primary: DatabasePool<B>,
        replicas: Vec<DatabasePool<B>>,
        config: ReadWriteConfig,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let replica_health = Arc::new(
            replicas
                .iter()
                .map(|_| ReplicaHealth::default())
                .collect::<Vec<_>>(),
        );
        Self {
            primary,
            replicas,
            config,
            next_replica: Arc::new(AtomicUsize::new(0)),
            created_at: clock.monotonic_now(),
            clock,
            ryow: Arc::new(RyowTracker::default()),
            replica_health,
        }
    }

    fn elapsed_nanos(&self) -> u64 {
        self.clock
            .monotonic_now()
            .saturating_duration_since(self.created_at)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }

    /// Returns a reference to the primary pool.
    pub fn primary(&self) -> &DatabasePool<B> {
        &self.primary
    }

    /// Returns the configured replica pools.
    pub fn replicas(&self) -> &[DatabasePool<B>] {
        &self.replicas
    }

    /// Returns the pool routing configuration.
    pub fn config(&self) -> &ReadWriteConfig {
        &self.config
    }

    /// Records that a write occurred now for the token-less global context, pinning
    /// subsequent token-less reads to the primary pool for [`ReadWriteConfig::ryow_window`].
    pub fn record_write(&self) {
        self.record_write_for(GLOBAL_RYOW_TOKEN);
    }

    /// Records that a write occurred now for `token`.
    ///
    /// Why: read-your-own-writes only needs to hold for the caller that performed the write.
    /// Tracking writes per caller token keeps one request's write from pinning every other
    /// request's reads to the primary pool.
    pub fn record_write_for(&self, token: &str) {
        let now = self.elapsed_nanos();
        let window = self.config.ryow_window.as_nanos().min(u64::MAX as u128) as u64;
        let mut writes = self.ryow.writes.lock().unwrap_or_else(|p| p.into_inner());
        writes.insert(token.into(), now.saturating_add(1));
        // Prune expired tokens so per-caller state stays bounded by the active request count.
        writes.retain(|_, last| now.saturating_sub(last.saturating_sub(1)) < window);
    }

    /// Returns `true` if a write was recorded for the global context within
    /// [`ReadWriteConfig::ryow_window`].
    pub fn is_within_ryow_window(&self) -> bool {
        self.is_within_ryow_window_for(GLOBAL_RYOW_TOKEN)
    }

    /// Returns `true` if a write was recorded for `token` within
    /// [`ReadWriteConfig::ryow_window`].
    pub fn is_within_ryow_window_for(&self, token: &str) -> bool {
        let window = self.config.ryow_window.as_nanos().min(u64::MAX as u128) as u64;
        if window == 0 {
            return false;
        }
        let now = self.elapsed_nanos();
        let writes = self.ryow.writes.lock().unwrap_or_else(|p| p.into_inner());
        writes
            .get(token)
            .is_some_and(|last| now.saturating_sub(last.saturating_sub(1)) < window)
    }

    /// Selects a replica pool via round-robin (skipping closed replicas when configured),
    /// or falls back to the primary pool if no healthy replica is available.
    pub fn replica_or_primary(&self) -> &DatabasePool<B> {
        let len = self.replicas.len();
        if len == 0 {
            return &self.primary;
        }

        if !self.config.skip_unhealthy_replicas {
            let start = self.next_replica.fetch_add(1, Ordering::Relaxed) % len;
            return &self.replicas[start];
        }

        let now = self.elapsed_nanos();
        match select_replica_index(len, &self.next_replica, &self.replica_health, now, |idx| {
            self.replicas[idx].status().is_closed
        }) {
            Some(idx) => &self.replicas[idx],
            None => &self.primary,
        }
    }

    /// Selects the pool to use for a token-less read: see [`Self::read_pool_for`].
    pub fn read_pool(&self) -> &DatabasePool<B> {
        self.read_pool_for(GLOBAL_RYOW_TOKEN)
    }

    /// Selects the pool to use for a read in `token`'s context: primary if no replicas exist,
    /// all replicas are closed/unhealthy, or `token` wrote within `ryow_window`; otherwise
    /// round-robins across healthy replicas.
    pub fn read_pool_for(&self, token: &str) -> &DatabasePool<B> {
        if self.replicas.is_empty() || self.is_within_ryow_window_for(token) {
            return &self.primary;
        }
        self.replica_or_primary()
    }

    fn replica_index(&self, replica: &DatabasePool<B>) -> Option<usize> {
        self.replicas
            .iter()
            .position(|candidate| std::ptr::eq(candidate, replica))
    }

    fn mark_replica_unhealthy(&self, replica: &DatabasePool<B>) {
        if let Some(idx) = self.replica_index(replica) {
            let interval = self
                .config
                .replica_probe_interval
                .as_nanos()
                .min(u64::MAX as u128 - 1) as u64;
            let until = self.elapsed_nanos().saturating_add(interval);
            self.replica_health[idx]
                .unhealthy_until_plus_one
                .store(until.saturating_add(1), Ordering::Release);
        }
    }

    fn mark_replica_healthy(&self, replica: &DatabasePool<B>) {
        if let Some(idx) = self.replica_index(replica) {
            self.replica_health[idx]
                .unhealthy_until_plus_one
                .store(0, Ordering::Release);
        }
    }

    /// Probes one replica with `SELECT 1`, updating its health marker.
    async fn probe_replica(&self, replica: &DatabasePool<B>) -> Result<(), PersistenceError> {
        match replica.query_scalar("SELECT 1").await {
            Ok(_) => {
                self.mark_replica_healthy(replica);
                Ok(())
            }
            Err(err) => {
                self.mark_replica_unhealthy(replica);
                Err(err)
            }
        }
    }

    /// Probes every open replica, restoring healthy ones to rotation and extending the
    /// back-off of failed ones.
    ///
    /// Call this periodically (for example from a background task) to recover replicas
    /// without waiting for a user read to hit them.
    pub async fn probe_replicas(&self) {
        for replica in &self.replicas {
            if !replica.status().is_closed {
                let _ = self.probe_replica(replica).await;
            }
        }
    }

    /// Runs a read against the selected replica, falling back to the primary on error.
    async fn read_with_fallback<'a, T: 'a, F>(&'a self, op: F) -> Result<T, PersistenceError>
    where
        F: Fn(
            &'a DatabasePool<B>,
        ) -> Pin<Box<dyn Future<Output = Result<T, PersistenceError>> + Send + 'a>>,
    {
        let replica = self.read_pool();
        if std::ptr::eq(replica, &self.primary) {
            return op(&self.primary).await;
        }
        match op(replica).await {
            Ok(value) => Ok(value),
            Err(_) => {
                // Why: probe before pinning the replica out of rotation. A query-level error
                // on an otherwise reachable replica must not remove it from round-robin.
                let _ = self.probe_replica(replica).await;
                op(&self.primary).await
            }
        }
    }

    /// Executes a SQL or DDL statement on the primary pool and records a write.
    pub async fn execute(&self, statement: &str) -> Result<u64, PersistenceError> {
        let affected = self.primary.execute(statement).await?;
        self.record_write();
        Ok(affected)
    }

    /// Executes a parameterized SQL statement on the primary pool and records a write.
    pub async fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<u64, PersistenceError> {
        let affected = self.primary.execute_params(statement, params).await?;
        self.record_write();
        Ok(affected)
    }

    /// Executes an explicit transaction on the primary pool and records a write on commit.
    pub async fn transaction<T, E, F, Fut>(&self, f: F) -> Result<T, PersistenceError>
    where
        F: FnOnce(B::Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        PersistenceError: From<E>,
    {
        let value = self.primary.transaction(f).await?;
        self.record_write();
        Ok(value)
    }

    /// Fetches all matching rows as generic [`DbRow`] records from [`Self::read_pool`].
    pub async fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<Vec<DbRow>, PersistenceError> {
        self.read_with_fallback(|pool| Box::pin(pool.fetch_all(statement, params)))
            .await
    }

    /// Fetches all matching rows from [`Self::read_pool`] and maps them into `R` via [`FromRow`].
    pub async fn fetch_all_as<R: FromRow>(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<Vec<R>, PersistenceError> {
        self.read_with_fallback(|pool| Box::pin(pool.fetch_all_as(statement, params)))
            .await
    }

    /// Fetches an optional single row as [`DbRow`] from [`Self::read_pool`].
    pub async fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<Option<DbRow>, PersistenceError> {
        self.read_with_fallback(|pool| Box::pin(pool.fetch_optional(statement, params)))
            .await
    }

    /// Fetches an optional single row from [`Self::read_pool`] and maps it into `R` via [`FromRow`].
    pub async fn fetch_optional_as<R: FromRow>(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<Option<R>, PersistenceError> {
        self.read_with_fallback(|pool| Box::pin(pool.fetch_optional_as(statement, params)))
            .await
    }

    /// Fetches exactly one row as [`DbRow`] from [`Self::read_pool`].
    pub async fn fetch_one(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<DbRow, PersistenceError> {
        self.read_with_fallback(|pool| Box::pin(pool.fetch_one(statement, params)))
            .await
    }

    /// Fetches exactly one row from [`Self::read_pool`] and maps it into `R` via [`FromRow`].
    pub async fn fetch_one_as<R: FromRow>(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> Result<R, PersistenceError> {
        self.read_with_fallback(|pool| Box::pin(pool.fetch_one_as(statement, params)))
            .await
    }

    /// Returns a combined status snapshot for the primary and all replica pools.
    pub fn status(&self) -> ReadWritePoolStatus {
        let primary = self.primary.status();
        let replicas: Vec<PoolStatus> = self.replicas.iter().map(DatabasePool::status).collect();
        let healthy_replicas = replicas.iter().filter(|s| !s.is_closed).count();
        ReadWritePoolStatus {
            primary,
            replicas,
            healthy_replicas,
            within_ryow_window: self.is_within_ryow_window(),
        }
    }

    /// Creates a Rume [`HealthCheck`] reporting primary and replica health.
    pub fn health_check(&self, name: impl Into<String>) -> ReadWriteHealthCheck<B> {
        ReadWriteHealthCheck {
            name: name.into(),
            pool: self.clone(),
        }
    }
}

/// Health check implementation for [`ReadWritePool`].
#[derive(Debug)]
pub struct ReadWriteHealthCheck<B: DatabaseBackend> {
    name: String,
    pool: ReadWritePool<B>,
}

impl<B: DatabaseBackend> Clone for ReadWriteHealthCheck<B> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            pool: self.pool.clone(),
        }
    }
}

impl<B: DatabaseBackend> HealthCheck for ReadWriteHealthCheck<B> {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
        let name = self.name.clone();
        let pool = self.pool.clone();

        Box::pin(async move {
            let primary_res = pool
                .primary()
                .health_check(format!("{name}-primary"))
                .run()
                .await;

            let mut unhealthy_replicas = 0usize;
            for (idx, replica) in pool.replicas().iter().enumerate() {
                let res = replica
                    .health_check(format!("{name}-replica-{idx}"))
                    .run()
                    .await;
                if res.status != HealthStatus::Ok {
                    unhealthy_replicas += 1;
                }
            }

            let replica_count = pool.replicas().len();
            let healthy_replicas = replica_count.saturating_sub(unhealthy_replicas);

            let mut meta = BTreeMap::new();
            meta.insert(
                "primary_status".to_string(),
                serde_json::json!(primary_res.status),
            );
            meta.insert(
                "replica_count".to_string(),
                serde_json::json!(replica_count),
            );
            meta.insert(
                "healthy_replicas".to_string(),
                serde_json::json!(healthy_replicas),
            );
            meta.insert(
                "within_ryow_window".to_string(),
                serde_json::json!(pool.is_within_ryow_window()),
            );

            if primary_res.status == HealthStatus::Failed {
                return HealthCheckResult {
                    name,
                    status: HealthStatus::Failed,
                    message: format!("primary pool unhealthy: {}", primary_res.message),
                    meta,
                    cached: false,
                    duration_ms: None,
                };
            }

            if unhealthy_replicas > 0 {
                return HealthCheckResult {
                    name,
                    status: HealthStatus::Warning,
                    message: format!(
                        "{unhealthy_replicas} of {replica_count} replica pools unhealthy; primary healthy"
                    ),
                    meta,
                    cached: false,
                    duration_ms: None,
                };
            }

            HealthCheckResult {
                name,
                status: HealthStatus::Ok,
                message: format!("primary and all {replica_count} replica pools healthy"),
                meta,
                cached: false,
                duration_ms: None,
            }
        })
    }
}

/// Chooses a replica by round-robin, skipping closed pools and replicas whose
/// health probe is still in the future.
///
/// Split out of [`ReadWritePool::replica_or_primary`] so the atomic protocol can
/// be modelled under loom without constructing database pools.
fn select_replica_index(
    len: usize,
    next_replica: &AtomicUsize,
    replica_health: &[ReplicaHealth],
    elapsed_nanos: u64,
    is_closed: impl Fn(usize) -> bool,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let start = next_replica.fetch_add(1, Ordering::Relaxed) % len;
    for offset in 0..len {
        let idx = (start + offset) % len;
        if is_closed(idx) {
            continue;
        }
        // A replica that failed a read and its probe stays out of rotation until the
        // probe interval elapses; the next read then doubles as its health probe.
        let until_plus_one = replica_health[idx]
            .unhealthy_until_plus_one
            .load(Ordering::Acquire);
        if until_plus_one != 0 && until_plus_one - 1 > elapsed_nanos {
            continue;
        }
        return Some(idx);
    }
    None
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::persistence::{DatabaseConfig, DatabasePool, SqliteBackend};

    #[derive(Debug, PartialEq, Eq)]
    struct TagRow(String);

    impl FromRow for TagRow {
        fn from_row(row: &DbRow) -> Result<Self, PersistenceError> {
            row.get::<String>("name").map(Self)
        }
    }

    #[tokio::test]
    async fn read_write_pool_round_robins_across_healthy_replicas_and_skips_closed() {
        let primary = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("primary"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let r1 = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("r1"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let r2 = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("r2"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let r3 = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("r3"),
            DatabaseConfig::new("sqlite::memory:"),
        );

        primary
            .execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('primary');")
            .await
            .unwrap();
        r1.execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('r1');")
            .await
            .unwrap();
        r2.execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('r2');")
            .await
            .unwrap();
        r3.execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('r3');")
            .await
            .unwrap();

        let pool = ReadWritePool::new(
            primary,
            vec![r1.clone(), r2.clone(), r3.clone()],
            ReadWriteConfig::default(),
        );

        let mut seen = Vec::new();
        for _ in 0..6 {
            let tag = pool
                .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
                .await
                .unwrap();
            seen.push(tag.0);
        }
        assert_eq!(seen, vec!["r1", "r2", "r3", "r1", "r2", "r3"]);

        // Close r2 and verify subsequent reads skip it.
        r2.close_async().await;
        let mut seen_after_close = Vec::new();
        for _ in 0..4 {
            let tag = pool
                .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
                .await
                .unwrap();
            seen_after_close.push(tag.0);
        }
        assert!(!seen_after_close.iter().any(|t| t == "r2"));
        assert!(seen_after_close.iter().any(|t| t == "r1"));
        assert!(seen_after_close.iter().any(|t| t == "r3"));

        // Close remaining replicas and verify fallback to primary.
        r1.close_async().await;
        r3.close_async().await;
        let fallback = pool
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .unwrap();
        assert_eq!(fallback.0, "primary");
    }

    #[tokio::test]
    async fn read_write_pool_replica_health_probe_uses_the_injected_clock() {
        use rume_foundation::time::TestClock;

        let primary = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("primary"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let replica = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("replica"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let probe_interval = Duration::from_secs(10);
        let clock = Arc::new(TestClock::frozen_at(rume_foundation::time::now()));
        let pool = ReadWritePool::with_clock(
            primary.clone(),
            vec![replica.clone()],
            ReadWriteConfig::default()
                .with_skip_unhealthy_replicas(true)
                .with_replica_probe_interval(probe_interval),
            clock.clone(),
        );

        assert!(std::ptr::eq(pool.read_pool(), &pool.replicas()[0]));
        pool.mark_replica_unhealthy(&pool.replicas()[0]);
        assert!(
            std::ptr::eq(pool.read_pool(), pool.primary()),
            "an unhealthy replica must be skipped"
        );

        // Before the probe interval elapses the replica stays out of rotation.
        clock.advance(probe_interval - Duration::from_millis(1));
        assert!(std::ptr::eq(pool.read_pool(), pool.primary()));

        // After it, the next read doubles as the health probe.
        clock.advance(Duration::from_millis(1));
        assert!(
            std::ptr::eq(pool.read_pool(), &pool.replicas()[0]),
            "the injected clock must decide when the replica is probed again"
        );
    }

    #[tokio::test]
    async fn read_write_pool_falls_back_to_primary_when_no_replicas() {
        let primary = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("primary"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        primary
            .execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .await
            .unwrap();

        let pool = ReadWritePool::new(primary, vec![], ReadWriteConfig::default());
        assert!(pool.replicas().is_empty());

        pool.execute("INSERT INTO items (id, name) VALUES (1, 'alpha')")
            .await
            .unwrap();
        let row = pool
            .fetch_one("SELECT name FROM items WHERE id = 1", &[])
            .await
            .unwrap();
        assert_eq!(row.get::<String>("name").unwrap(), "alpha");
    }

    #[tokio::test]
    async fn read_write_pool_honors_ryow_window_after_write() {
        let primary = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("primary"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let replica = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("replica"),
            DatabaseConfig::new("sqlite::memory:"),
        );

        primary
            .execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('primary');")
            .await
            .unwrap();
        replica
            .execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('replica');")
            .await
            .unwrap();

        let config = ReadWriteConfig {
            ryow_window: Duration::from_millis(80),
            skip_unhealthy_replicas: true,
            replica_probe_interval: Duration::from_secs(30),
        };
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let pool = ReadWritePool::with_clock(primary, vec![replica], config, clock.clone());

        // Before any write, reads go to replica.
        let before = pool
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .unwrap();
        assert_eq!(before.0, "replica");

        // After a write, reads within ryow_window route to primary.
        pool.execute("CREATE TABLE IF NOT EXISTS dummy (id INTEGER)")
            .await
            .unwrap();
        let during = pool
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .unwrap();
        assert_eq!(during.0, "primary");

        // Once ryow_window elapses, reads return to replica.
        clock.advance(Duration::from_millis(100));
        let after = pool
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .unwrap();
        assert_eq!(after.0, "replica");
    }

    #[tokio::test]
    async fn read_write_pool_scopes_ryow_per_caller_token() {
        let primary = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("primary"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let replica = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("replica"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        primary
            .execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('primary');")
            .await
            .unwrap();
        replica
            .execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('replica');")
            .await
            .unwrap();
        let pool = ReadWritePool::new(
            primary,
            vec![replica],
            ReadWriteConfig::default().with_ryow_window(Duration::from_secs(30)),
        );

        pool.record_write_for("request-a");
        assert!(pool.is_within_ryow_window_for("request-a"));
        assert!(
            !pool.is_within_ryow_window_for("request-b"),
            "one caller's write must not pin another caller's reads"
        );
        assert!(!pool.is_within_ryow_window());

        let a = pool
            .read_pool_for("request-a")
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .unwrap();
        assert_eq!(a.0, "primary");
        let b = pool
            .read_pool_for("request-b")
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .unwrap();
        assert_eq!(b.0, "replica");
    }

    #[tokio::test]
    async fn read_write_pool_falls_back_to_primary_when_replica_read_fails() {
        let primary = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("primary"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        let replica = DatabasePool::new(
            SqliteBackend::in_memory().await.expect("replica"),
            DatabaseConfig::new("sqlite::memory:"),
        );
        primary
            .execute("CREATE TABLE tag (name TEXT NOT NULL); INSERT INTO tag VALUES ('primary');")
            .await
            .unwrap();
        // The replica is reachable but lacks the table, so the read fails while the probe
        // (`SELECT 1`) succeeds: the read must retry on the primary without pinning the
        // replica out of rotation.
        let pool = ReadWritePool::new(primary, vec![replica], ReadWriteConfig::default());

        let row = pool
            .fetch_one_as::<TagRow>("SELECT name FROM tag LIMIT 1", &[])
            .await
            .expect("fallback to primary");
        assert_eq!(row.0, "primary");

        pool.probe_replicas().await;
    }

    /// Loom exhaustively interleaves a concurrent health marker write with
    /// replica selection: a published marker always removes the replica from
    /// rotation before its probe interval, and the marker's atomics are
    /// race-free.
    #[cfg(rume_loom)]
    #[test]
    fn loom_replica_selection_skips_a_published_unhealthy_marker() {
        loom::model(|| {
            let probe_interval_nanos = 10u64;
            let health = Arc::new(vec![ReplicaHealth::default()]);
            let next = Arc::new(AtomicUsize::new(0));

            let marker = {
                let health = Arc::clone(&health);
                loom::thread::spawn(move || {
                    health[0]
                        .unhealthy_until_plus_one
                        .store(probe_interval_nanos + 1, Ordering::Release);
                })
            };
            let selector = {
                let health = Arc::clone(&health);
                let next = Arc::clone(&next);
                loom::thread::spawn(move || {
                    // Any selection is allowed here only if the marker was not
                    // yet visible; the post-join assertions pin the rest.
                    let _ = select_replica_index(1, &next, &health, 0, |_| false);
                })
            };
            marker.join().expect("marker thread");
            selector.join().expect("selector thread");

            assert_eq!(
                select_replica_index(1, &next, &health, 0, |_| false),
                None,
                "a published marker must keep the replica out of rotation"
            );
            assert_eq!(
                select_replica_index(1, &next, &health, probe_interval_nanos, |_| false),
                Some(0),
                "after the probe interval the replica returns to rotation"
            );
        });
    }
}
