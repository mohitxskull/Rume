//! Health check contracts and concurrent runner.
//!
//! Provides concurrent health checking with per-check timeouts, optional
//! result caching (shared across clones via `Arc`), and singleflight
//! stampede suppression.

use parking_lot::RwLock;
use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::time::{Clock, MonotonicInstant, SystemClock};

use serde::Serialize;
use tokio::time::timeout;

/// Health check result status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    /// The check passed.
    Ok,
    /// The check passed with a warning.
    Warning,
    /// The check failed.
    Failed,
}

/// A single health check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthCheckResult {
    /// Name of the check.
    pub name: String,
    /// Outcome status.
    pub status: HealthStatus,
    /// Human-readable message.
    pub message: String,
    /// Structured metadata attached to the result.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, serde_json::Value>,
    /// Whether the result came from the cache.
    pub cached: bool,
    /// Execution duration in milliseconds, when measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl HealthCheckResult {
    /// Creates a healthy result.
    ///
    /// ```
    /// use rume_foundation::health::{HealthCheckResult, HealthStatus};
    ///
    /// let result = HealthCheckResult::ok("db", "reachable");
    /// assert_eq!(result.status, HealthStatus::Ok);
    /// ```
    pub fn ok(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: HealthStatus::Ok,
            message: message.into(),
            meta: BTreeMap::new(),
            cached: false,
            duration_ms: None,
        }
    }

    /// Creates a warning result.
    pub fn warning(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: HealthStatus::Warning,
            message: message.into(),
            meta: BTreeMap::new(),
            cached: false,
            duration_ms: None,
        }
    }

    /// Creates a failed result.
    pub fn failed(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: HealthStatus::Failed,
            message: message.into(),
            meta: BTreeMap::new(),
            cached: false,
            duration_ms: None,
        }
    }

    /// Attaches metadata to the health check result.
    pub fn with_meta(
        mut self,
        key: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.meta.insert(key.into(), value.into());
        self
    }

    /// Attaches execution duration in milliseconds.
    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.duration_ms = Some(duration_ms);
        self
    }
}

/// A health check that can be registered.
pub trait HealthCheck: Send + Sync + std::fmt::Debug {
    /// Name of the check.
    fn name(&self) -> &str;
    /// Runs the check.
    fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>>;
}

/// Observer notified after each health check executes.
///
/// Why: Keeps `rume-foundation` independent of `rume-observability` while
/// allowing metrics registries to record health check latency and status.
pub trait HealthCheckObserver: Send + Sync + std::fmt::Debug {
    /// Records one health check execution.
    fn record_health_check(&self, name: &str, status: HealthStatus, duration: Duration);
}

/// A full health report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthReport {
    /// Whether every check passed.
    pub is_healthy: bool,
    /// Aggregate status string.
    pub status: String,
    /// RFC 3339 timestamp of completion.
    pub finished_at: String,
    /// Debug information attached to the report.
    pub debug_info: BTreeMap<String, serde_json::Value>,
    /// Individual check results.
    pub checks: Vec<HealthCheckResult>,
}

/// Default per-check timeout: 5 seconds.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Registry of health checks.
///
/// Checks run concurrently on each [`run`](Self::run) call. Each check is
/// wrapped in a [`tokio::time::timeout`]; a check that exceeds the timeout is
/// marked [`HealthStatus::Failed`]. When a `cache_ttl` is set, results are
/// cached internally behind an [`Arc`]`<`[`RwLock`]`<...>>` so that cloned
/// [`HealthChecks`] share the same application-wide cache rather than each
/// getting an independent copy.
#[derive(Debug)]
pub struct HealthChecks {
    checks: Vec<Arc<dyn HealthCheck>>,
    /// Track registered check names to reject duplicates.
    names: HashSet<String>,
    timeout: Duration,
    cache_ttl: Option<Duration>,
    cache: Arc<RwLock<BTreeMap<String, (MonotonicInstant, HealthCheckResult)>>>,
    singleflight:
        Arc<tokio::sync::Mutex<Option<tokio::sync::watch::Receiver<Option<HealthReport>>>>>,
    observer: Option<Arc<dyn HealthCheckObserver>>,
    clock: Arc<dyn Clock>,
}

impl HealthChecks {
    /// Create a new empty health checks registry.
    ///
    /// Default timeout is 5 seconds and caching is disabled.
    pub fn new() -> Self {
        Self {
            checks: Vec::new(),
            names: HashSet::new(),
            timeout: DEFAULT_TIMEOUT,
            cache_ttl: None,
            cache: Arc::new(RwLock::new(BTreeMap::new())),
            singleflight: Arc::new(tokio::sync::Mutex::new(None)),
            observer: None,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` for cache TTL and per-check latency measurement.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Register a health check, returning an error if its name is already taken.
    ///
    /// Health check names must be unique because the result cache keys on
    /// name — a duplicate name would let one check's result overwrite another's.
    pub fn register(mut self, check: impl HealthCheck + 'static) -> Result<Self, String> {
        self.try_add(check)?;
        Ok(self)
    }

    /// Add a health check by mutable reference, returning an error if a check
    /// with the same name is already registered.
    pub fn try_add(&mut self, check: impl HealthCheck + 'static) -> Result<(), String> {
        let name = check.name().to_string();
        if !self.names.insert(name.clone()) {
            return Err(format!(
                "health check '{name}' is registered more than once"
            ));
        }
        self.checks.push(Arc::new(check));
        Ok(())
    }

    /// Merges `other`'s checks into this registry, skipping duplicate names.
    ///
    /// The receiver keeps its timeout, cache and observer configuration.
    pub fn merge(&mut self, other: HealthChecks) {
        for check in other.checks {
            if self.names.insert(check.name().to_string()) {
                self.checks.push(check);
            }
        }
    }

    /// Add a health check by mutable reference, returning an error on a duplicate name.
    pub fn add(&mut self, check: impl HealthCheck + 'static) -> Result<(), String> {
        self.try_add(check)
    }

    /// Set the per-check timeout. A check that does not complete within this
    /// duration is marked [`HealthStatus::Failed`].
    ///
    /// Default: 5 seconds.
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = duration;
        self
    }

    /// Set the optional result cache TTL.
    ///
    /// When `Some(ttl)`, per-check results are cached at completion time and
    /// subsequent [`run`](Self::run) calls return cached results (`cached: true`)
    /// when every registered check has an entry strictly younger than `ttl`
    /// (`elapsed < ttl`, so `Duration::ZERO` or an empty registry never hits the
    /// cache). Concurrent callers share a singleflight execution where the
    /// leader returns `cached: false` and followers read the cached entries.
    /// When `None`, caching and singleflight suppression are disabled.
    pub fn cache_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Attaches a [`HealthCheckObserver`] so executed health checks
    /// automatically record latency and status.
    pub fn with_observer(mut self, observer: Arc<dyn HealthCheckObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Retrieves a cached report if the registry is non-empty and every
    /// registered check has a fresh result strictly within `ttl` (`elapsed < ttl`),
    /// marking each returned check with `cached: true`.
    fn get_cached_report(&self, ttl: Duration) -> Option<HealthReport> {
        let now = self.clock.monotonic_now();
        let cache = self.cache.read();
        if self.checks.is_empty() {
            return None;
        }
        let all_cached = self.checks.iter().all(|check| {
            cache
                .get(check.name())
                .is_some_and(|(instant, _)| now.saturating_duration_since(*instant) < ttl)
        });
        if all_cached {
            let checks = self
                .checks
                .iter()
                .map(|check| {
                    // Why: `all_cached` above guarantees an entry, but a
                    // cache lookup must never be able to panic the health
                    // endpoint. Fall back to a failed result if it vanished.
                    let mut result = cache
                        .get(check.name())
                        .map(|(_, result)| result.clone())
                        .unwrap_or_else(|| {
                            HealthCheckResult::failed(
                                check.name(),
                                "cached result missing for registered check",
                            )
                        });
                    result.cached = true;
                    result
                })
                .collect::<Vec<_>>();
            Some(Self::build_report(checks, &*self.clock))
        } else {
            None
        }
    }

    /// Run all checks concurrently without cache interaction.
    async fn execute_checks(&self) -> HealthReport {
        let mut handles: Vec<(String, tokio::task::JoinHandle<HealthCheckResult>)> = Vec::new();
        for check in &self.checks {
            let name = check.name().to_string();
            let check = Arc::clone(check);
            let timeout_duration = self.timeout;
            let clock = Arc::clone(&self.clock);
            handles.push((
                name.clone(),
                tokio::spawn(async move {
                    let start = clock.monotonic_now();
                    match timeout(timeout_duration, check.run()).await {
                        Ok(mut result) => {
                            if result.duration_ms.is_none() {
                                result.duration_ms = Some(
                                    clock
                                        .monotonic_now()
                                        .saturating_duration_since(start)
                                        .as_millis() as u64,
                                );
                            }
                            result
                        }
                        Err(_elapsed) => HealthCheckResult {
                            name,
                            status: HealthStatus::Failed,
                            message: format!("health check timed out after {:?}", timeout_duration),
                            meta: BTreeMap::new(),
                            cached: false,
                            duration_ms: Some(
                                clock
                                    .monotonic_now()
                                    .saturating_duration_since(start)
                                    .as_millis() as u64,
                            ),
                        },
                    }
                }),
            ));
        }

        let mut checks = Vec::with_capacity(handles.len());
        for (name, handle) in handles {
            // A join error means the check task itself panicked; treat as Failed.
            checks.push(handle.await.unwrap_or_else(move |_| HealthCheckResult {
                name,
                status: HealthStatus::Failed,
                message: "health check task panicked".to_string(),
                meta: BTreeMap::new(),
                cached: false,
                duration_ms: None,
            }));
        }

        if let Some(observer) = &self.observer {
            for check in &checks {
                let duration = Duration::from_millis(check.duration_ms.unwrap_or(0));
                observer.record_health_check(&check.name, check.status.clone(), duration);
            }
        }

        Self::build_report(checks, &*self.clock)
    }

    /// Run all registered checks concurrently and produce a report.
    ///
    /// Each check is spawned on a task and wrapped in a per-check timeout.
    /// Results are aggregated: any [`HealthStatus::Failed`] → overall `"error"`
    /// (503 on `/health/ready`); any [`HealthStatus::Warning`] with no
    /// `Failed` → overall `"warning"` (degraded, 503); all [`HealthStatus::Ok`]
    /// → overall `"ok"` (200).
    ///
    /// When `cache_ttl` is enabled, concurrent requests are protected by
    /// singleflight stampede suppression to prevent probe herds.
    pub async fn run(&self) -> HealthReport {
        if let Some(ttl) = self.cache_ttl {
            if let Some(report) = self.get_cached_report(ttl) {
                return report;
            }

            // Singleflight stampede suppression
            loop {
                let (waiter, leader_tx) = {
                    let mut sf = self.singleflight.lock().await;
                    // Re-check under lock in case another probe just completed
                    if let Some(report) = self.get_cached_report(ttl) {
                        return report;
                    }
                    if let Some(existing) = &*sf {
                        (Some(existing.clone()), None)
                    } else {
                        let (tx, rx) = tokio::sync::watch::channel(None);
                        *sf = Some(rx);
                        (None, Some(tx))
                    }
                };

                if let Some(mut rx) = waiter {
                    let waited = rx
                        .wait_for(|val| val.is_some())
                        .await
                        .map(|guard| guard.clone());
                    match waited {
                        Ok(Some(mut report)) => {
                            // Why: return the leader's published report directly (marked
                            // `cached = true`) instead of re-querying `get_cached_report(ttl)`,
                            // so singleflight still coalesces concurrent callers when
                            // `ttl == Duration::ZERO` or the check outlived a short TTL (`RC-35`).
                            for check in &mut report.checks {
                                check.cached = true;
                            }
                            return report;
                        }
                        Ok(None) => continue,
                        Err(_) => {
                            let mut sf = self.singleflight.lock().await;
                            // Why: only clear the slot if it still points to the
                            // cancelled leader's channel. Otherwise a second waking
                            // follower would wipe a newly elected Leader L2's slot,
                            // breaking stampede suppression.
                            if sf
                                .as_ref()
                                .is_some_and(|existing| existing.same_channel(&rx))
                            {
                                *sf = None;
                            }
                            continue;
                        }
                    }
                }

                // Leader executes the checks
                let report = self.execute_checks().await;

                // Persist fresh results
                {
                    let mut cache = self.cache.write();
                    for result in &report.checks {
                        cache.insert(
                            result.name.clone(),
                            (self.clock.monotonic_now(), result.clone()),
                        );
                    }
                }

                // Publish to waiters BEFORE clearing the slot, so a follower
                // that subscribes between the publish and the clear still
                // observes the latest value via wait_for().
                if let Some(tx) = leader_tx {
                    let _ = tx.send(Some(report.clone()));
                }

                // Clear singleflight slot after publishing.
                {
                    let mut sf = self.singleflight.lock().await;
                    *sf = None;
                }

                return report;
            }
        }

        self.execute_checks().await
    }

    /// Aggregate check results into a [`HealthReport`].
    fn build_report(checks: Vec<HealthCheckResult>, clock: &dyn Clock) -> HealthReport {
        let mut is_healthy = true;
        let mut status = "ok".to_string();

        for result in &checks {
            let healthy = matches!(result.status, HealthStatus::Ok);
            if !healthy {
                is_healthy = false;
            }
            match result.status {
                HealthStatus::Ok => {}
                HealthStatus::Warning => {
                    if status == "ok" {
                        status = "warning".to_string();
                    }
                }
                HealthStatus::Failed => status = "error".to_string(),
            }
        }

        HealthReport {
            is_healthy,
            status,
            finished_at: clock.now().to_rfc3339(),
            debug_info: debug_info(),
            checks,
        }
    }
}

impl Clone for HealthChecks {
    fn clone(&self) -> Self {
        Self {
            checks: self.checks.clone(),
            names: self.names.clone(),
            timeout: self.timeout,
            cache_ttl: self.cache_ttl,
            cache: Arc::clone(&self.cache),
            singleflight: Arc::clone(&self.singleflight),
            observer: self.observer.clone(),
            clock: Arc::clone(&self.clock),
        }
    }
}

impl Default for HealthChecks {
    fn default() -> Self {
        Self::new()
    }
}

fn debug_info() -> BTreeMap<String, serde_json::Value> {
    BTreeMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct StaticCheck {
        name: &'static str,
        status: HealthStatus,
    }

    impl HealthCheck for StaticCheck {
        fn name(&self) -> &str {
            self.name
        }

        fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
            let name = self.name.to_string();
            let status = self.status.clone();
            Box::pin(async move {
                HealthCheckResult {
                    name,
                    status,
                    message: "checked".to_string(),
                    meta: BTreeMap::new(),
                    cached: false,
                    duration_ms: None,
                }
            })
        }
    }

    #[tokio::test]
    async fn report_timestamp_comes_from_the_injected_clock() {
        let clock = Arc::new(crate::time::TestClock::frozen_at(
            chrono::DateTime::from_timestamp(1_000, 0).expect("valid instant"),
        ));
        let report = HealthChecks::new().with_clock(clock.clone()).run().await;
        assert_eq!(report.finished_at, clock.now().to_rfc3339());
    }

    #[tokio::test]
    async fn foundation_health_checks_aggregates_worst_status() {
        let ok_only = HealthChecks::new()
            .register(StaticCheck {
                name: "db",
                status: HealthStatus::Ok,
            })
            .expect("health check registration should succeed");
        let report = ok_only.run().await;
        assert!(report.is_healthy);
        assert_eq!(report.status, "ok");

        let warned = HealthChecks::new()
            .register(StaticCheck {
                name: "db",
                status: HealthStatus::Ok,
            })
            .expect("health check registration should succeed")
            .register(StaticCheck {
                name: "cache",
                status: HealthStatus::Warning,
            })
            .expect("health check registration should succeed");
        let report = warned.run().await;
        assert!(!report.is_healthy);
        assert_eq!(report.status, "warning");

        let failed = HealthChecks::new()
            .register(StaticCheck {
                name: "db",
                status: HealthStatus::Warning,
            })
            .expect("health check registration should succeed")
            .register(StaticCheck {
                name: "queue",
                status: HealthStatus::Failed,
            })
            .expect("health check registration should succeed");
        let report = failed.run().await;
        assert!(!report.is_healthy);
        assert_eq!(report.status, "error");
    }

    #[tokio::test]
    async fn health_check_cache_ttl_edge_cases_match_contract() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct CountingCheck {
            name: &'static str,
            runs: Arc<AtomicUsize>,
        }

        impl HealthCheck for CountingCheck {
            fn name(&self) -> &str {
                self.name
            }

            fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
                let name = self.name.to_string();
                let runs = Arc::clone(&self.runs);
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    HealthCheckResult {
                        name,
                        status: HealthStatus::Ok,
                        message: "ok".to_string(),
                        meta: BTreeMap::new(),
                        cached: false,
                        duration_ms: None,
                    }
                })
            }
        }

        // Empty registry never hits cache even when cache_ttl is set.
        let empty = HealthChecks::new().cache_ttl(Some(Duration::from_secs(60)));
        assert!(empty.get_cached_report(Duration::from_secs(60)).is_none());
        let empty_report = empty.run().await;
        assert!(empty_report.checks.is_empty());

        // Duration::ZERO never returns a cached result because elapsed < ZERO is always false.
        let zero_runs = Arc::new(AtomicUsize::new(0));
        let zero_ttl = HealthChecks::new()
            .cache_ttl(Some(Duration::ZERO))
            .register(CountingCheck {
                name: "db",
                runs: Arc::clone(&zero_runs),
            })
            .expect("health check registration should succeed");
        let r1 = zero_ttl.run().await;
        let r2 = zero_ttl.run().await;
        assert_eq!(zero_runs.load(Ordering::SeqCst), 2);
        assert!(!r1.checks[0].cached);
        assert!(!r2.checks[0].cached);

        // Positive TTL returns cached=true within TTL and re-runs once expired.
        // A TestClock makes expiry deterministic regardless of process uptime.
        let clock = Arc::new(crate::time::TestClock::frozen_at(
            chrono::DateTime::from_timestamp(0, 0).expect("valid instant"),
        ));
        let runs = Arc::new(AtomicUsize::new(0));
        let short_ttl = HealthChecks::new()
            .with_clock(clock.clone())
            .cache_ttl(Some(Duration::from_millis(40)))
            .register(CountingCheck {
                name: "db",
                runs: Arc::clone(&runs),
            })
            .expect("health check registration should succeed");
        let first = short_ttl.run().await;
        assert!(!first.checks[0].cached);
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let cached = short_ttl.run().await;
        assert!(cached.checks[0].cached);
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Advance the injected clock past TTL instead of sleeping.
        clock.advance(Duration::from_secs(10));
        let expired = short_ttl.run().await;
        assert!(!expired.checks[0].cached);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn singleflight_cancelled_leader_does_not_wipe_new_leader_slot() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        #[derive(Debug)]
        struct ControlledCheck {
            runs: Arc<AtomicUsize>,
            first_started: Arc<Notify>,
            second_started: Arc<Notify>,
            release_second: Arc<Notify>,
        }

        impl HealthCheck for ControlledCheck {
            fn name(&self) -> &str {
                "controlled"
            }

            fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
                let runs = Arc::clone(&self.runs);
                let first_started = Arc::clone(&self.first_started);
                let second_started = Arc::clone(&self.second_started);
                let release_second = Arc::clone(&self.release_second);
                Box::pin(async move {
                    let run_idx = runs.fetch_add(1, Ordering::SeqCst);
                    if run_idx == 0 {
                        first_started.notify_one();
                        // Hang forever until cancelled
                        std::future::pending::<()>().await;
                    } else if run_idx == 1 {
                        second_started.notify_one();
                        release_second.notified().await;
                    }
                    HealthCheckResult {
                        name: "controlled".to_string(),
                        status: HealthStatus::Ok,
                        message: "ok".to_string(),
                        meta: BTreeMap::new(),
                        cached: false,
                        duration_ms: None,
                    }
                })
            }
        }

        let runs = Arc::new(AtomicUsize::new(0));
        let first_started = Arc::new(Notify::new());
        let second_started = Arc::new(Notify::new());
        let release_second = Arc::new(Notify::new());

        let checks = Arc::new(
            HealthChecks::new()
                .cache_ttl(Some(Duration::from_secs(60)))
                .register(ControlledCheck {
                    runs: Arc::clone(&runs),
                    first_started: Arc::clone(&first_started),
                    second_started: Arc::clone(&second_started),
                    release_second: Arc::clone(&release_second),
                })
                .expect("health check registration should succeed"),
        );

        // Deterministically drive L1, F1, and F2 with explicit single-step polls so both
        // followers are guaranteed to attach to L1 before L1 is cancelled, and F2 is
        // guaranteed to process L1's closure while L2 is still running.
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());

        let mut l1 = Box::pin(checks.run());
        assert!(l1.as_mut().poll(&mut cx).is_pending());
        first_started.notified().await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        let mut f1 = Box::pin(checks.run());
        assert!(f1.as_mut().poll(&mut cx).is_pending());
        let mut f2 = Box::pin(checks.run());
        assert!(f2.as_mut().poll(&mut cx).is_pending());

        // Cancel L1; F1 becomes L2 and stays blocked on `release_second`.
        drop(l1);
        assert!(f1.as_mut().poll(&mut cx).is_pending());
        second_started.notified().await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        // Now poll stale follower F2 while L2 is still active; with the `same_channel`
        // guard, F2 must NOT wipe L2's slot and must attach to L2 instead of starting L3.
        assert!(f2.as_mut().poll(&mut cx).is_pending());
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        release_second.notify_waiters();
        let _ = f1.await;
        let _ = f2.await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn try_add_rejects_duplicate_health_check() {
        #[derive(Debug)]
        struct DummyCheck(&'static str);
        impl HealthCheck for DummyCheck {
            fn name(&self) -> &str {
                self.0
            }
            fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
                let name = self.0.to_string();
                Box::pin(async move {
                    HealthCheckResult {
                        name,
                        status: HealthStatus::Ok,
                        message: "ok".to_string(),
                        meta: BTreeMap::new(),
                        cached: false,
                        duration_ms: None,
                    }
                })
            }
        }

        let mut checks = HealthChecks::new();
        assert!(checks.try_add(DummyCheck("db")).is_ok());
        assert!(checks.try_add(DummyCheck("db")).is_err());
    }

    #[tokio::test]
    async fn singleflight_coalesces_concurrent_callers_with_zero_ttl() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        #[derive(Debug)]
        struct GatedCheck {
            runs: Arc<AtomicUsize>,
            started: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl HealthCheck for GatedCheck {
            fn name(&self) -> &str {
                "gated"
            }

            fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
                let runs = Arc::clone(&self.runs);
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    release.notified().await;
                    HealthCheckResult::ok("gated", "ok")
                })
            }
        }

        let runs = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let checks = Arc::new(
            HealthChecks::new()
                .cache_ttl(Some(Duration::ZERO))
                .register(GatedCheck {
                    runs: Arc::clone(&runs),
                    started: Arc::clone(&started),
                    release: Arc::clone(&release),
                })
                .expect("health check registration should succeed"),
        );

        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut leader = Box::pin(checks.run());
        assert!(leader.as_mut().poll(&mut cx).is_pending());
        started.notified().await;

        let mut follower = Box::pin(checks.run());
        assert!(follower.as_mut().poll(&mut cx).is_pending());

        release.notify_waiters();
        let (leader_report, follower_report) = tokio::join!(leader, follower);

        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "concurrent callers with Duration::ZERO TTL must coalesce onto a single execution"
        );
        assert!(!leader_report.checks[0].cached);
        assert!(follower_report.checks[0].cached);
    }
}
