//! Injectable clock for deterministic time.
//!
//! Framework and application code reads wall-clock time through [`now`]
//! instead of `SystemTime::now()` / `Utc::now()`. In production no clock is
//! scoped, so [`now`] falls back to [`SystemClock`]. Tests scope a
//! [`TestClock`] with [`scope`] and advance it explicitly, which makes
//! expiry, leases, and backoff deterministic without sleeps.
//!
//! # Example
//!
//! ```
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! use chrono::{TimeZone, Utc};
//! use rume_foundation::time::{TestClock, scope};
//!
//! # async fn example() {
//! let clock = Arc::new(TestClock::frozen_at(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()));
//!
//! let before = scope(clock.clone(), async { rume_foundation::time::now() }).await;
//! clock.advance(Duration::from_secs(25 * 3600));
//! let after = scope(clock.clone(), async { rume_foundation::time::now() }).await;
//!
//! assert_eq!(after - before, chrono::Duration::hours(25));
//! # }
//! ```

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use parking_lot::Mutex;

/// A wall-clock source.
pub trait Clock: std::fmt::Debug + Send + Sync + 'static {
    /// Current UTC instant.
    fn now(&self) -> DateTime<Utc>;

    /// Current UTC date.
    fn today(&self) -> NaiveDate {
        self.now().date_naive()
    }
}

/// Production clock backed by the operating system.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Manually controlled clock for tests and deterministic simulation.
///
/// ```
/// use chrono::DateTime;
/// use rume_foundation::time::TestClock;
///
/// let clock = TestClock::frozen_at(DateTime::from_timestamp(0, 0).unwrap());
/// let start = clock.now();
/// clock.advance(std::time::Duration::from_secs(60));
/// assert_eq!((clock.now() - start).num_seconds(), 60);
/// ```
#[derive(Debug, Clone)]
pub struct TestClock {
    now: Arc<Mutex<DateTime<Utc>>>,
}

impl TestClock {
    /// Creates a frozen clock at `at`.
    pub fn frozen_at(at: DateTime<Utc>) -> Self {
        Self {
            now: Arc::new(Mutex::new(at)),
        }
    }

    /// Returns the current frozen instant.
    pub fn now(&self) -> DateTime<Utc> {
        *self.now.lock()
    }

    /// Sets the current instant.
    pub fn set(&self, at: DateTime<Utc>) {
        *self.now.lock() = at;
    }

    /// Advances the clock by `by`, saturating at the representable maximum.
    pub fn advance(&self, by: Duration) {
        let delta = chrono::Duration::from_std(by).unwrap_or(chrono::Duration::MAX);
        let mut guard = self.now.lock();
        *guard = guard
            .checked_add_signed(delta)
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        Self::now(self)
    }
}

tokio::task_local! {
    static CURRENT_CLOCK: Arc<dyn Clock>;
}

/// Returns the scoped clock, if one is installed in this task.
pub fn try_clock() -> Option<Arc<dyn Clock>> {
    CURRENT_CLOCK.try_with(Arc::clone).ok()
}

/// Returns the current instant from the scoped clock, or the system clock.
pub fn now() -> DateTime<Utc> {
    try_clock()
        .map(|clock| clock.now())
        .unwrap_or_else(Utc::now)
}

/// Runs `future` with `clock` installed as the task-local clock.
///
/// The clock does not leak into sibling or spawned tasks; use this again inside
/// `tokio::spawn` if the spawned work needs it.
pub async fn scope<F>(clock: Arc<dyn Clock>, future: F) -> F::Output
where
    F: Future,
{
    CURRENT_CLOCK.scope(clock, future).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0)
            .single()
            .expect("valid instant")
    }

    #[test]
    fn test_clock_advances_manually() {
        let clock = TestClock::frozen_at(at(1_000));
        assert_eq!(clock.now(), at(1_000));
        clock.advance(Duration::from_secs(25 * 3600));
        assert_eq!(clock.now(), at(1_000 + 25 * 3600));
        clock.set(at(5));
        assert_eq!(clock.now(), at(5));
    }

    #[test]
    fn test_clock_saturates_instead_of_overflowing() {
        let clock = TestClock::frozen_at(DateTime::<Utc>::MAX_UTC);
        clock.advance(Duration::from_secs(u64::MAX / 2));
        assert_eq!(clock.now(), DateTime::<Utc>::MAX_UTC);
    }

    #[tokio::test]
    async fn scoped_clock_is_isolated_per_task() {
        let a = Arc::new(TestClock::frozen_at(at(10)));
        let b = Arc::new(TestClock::frozen_at(at(20)));

        let (seen_a, seen_b) = tokio::join!(
            scope(a.clone(), async { now() }),
            scope(b.clone(), async { now() }),
        );

        assert_eq!(seen_a, at(10));
        assert_eq!(seen_b, at(20));
        assert!(
            try_clock().is_none(),
            "scope must not leak into the parent task"
        );
    }

    #[tokio::test]
    async fn spawned_tasks_do_not_inherit_the_clock() {
        let clock = Arc::new(TestClock::frozen_at(at(42)));
        let spawned = scope(clock, async {
            tokio::spawn(async { try_clock().is_none() })
                .await
                .expect("join")
        })
        .await;
        assert!(spawned);
    }
}
