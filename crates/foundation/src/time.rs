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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use parking_lot::Mutex;

/// A monotonic instant used for elapsed-time math.
///
/// Unlike [`DateTime<Utc>`] it never jumps when the wall clock is adjusted, and
/// unlike a bare [`std::time::Instant`] it can be produced by an injectable
/// [`Clock`], so tests advance it deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicInstant(u64);

impl MonotonicInstant {
    /// The clock origin.
    pub const ZERO: Self = Self(0);

    /// Nanoseconds since the origin.
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Elapsed time since `earlier`, saturating at zero.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Elapsed time since `earlier`, or `None` if `earlier` is later.
    pub fn checked_duration_since(self, earlier: Self) -> Option<Duration> {
        self.0.checked_sub(earlier.0).map(Duration::from_nanos)
    }

    /// Adds `duration`, returning `None` on overflow instead of saturating.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        let nanos = u64::try_from(duration.as_nanos()).ok()?;
        self.0.checked_add(nanos).map(Self)
    }
}

impl std::ops::Add<Duration> for MonotonicInstant {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self {
        let nanos = u64::try_from(rhs.as_nanos()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(nanos))
    }
}

impl std::ops::Sub for MonotonicInstant {
    type Output = Duration;

    fn sub(self, rhs: Self) -> Duration {
        self.saturating_duration_since(rhs)
    }
}

impl std::ops::Sub<Duration> for MonotonicInstant {
    type Output = Self;

    fn sub(self, rhs: Duration) -> Self {
        let nanos = u64::try_from(rhs.as_nanos()).unwrap_or(u64::MAX);
        Self(self.0.saturating_sub(nanos))
    }
}

static MONOTONIC_ORIGIN: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

fn system_monotonic() -> MonotonicInstant {
    let nanos = MONOTONIC_ORIGIN.elapsed().as_nanos();
    MonotonicInstant(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// A wall-clock and monotonic time source.
pub trait Clock: std::fmt::Debug + Send + Sync + 'static {
    /// Current UTC instant.
    fn now(&self) -> DateTime<Utc>;

    /// Monotonic reading since an unspecified origin.
    ///
    /// Defaults to the process monotonic clock; [`TestClock`] overrides it so
    /// advancing the test clock advances both readings in lockstep.
    fn monotonic_now(&self) -> MonotonicInstant {
        system_monotonic()
    }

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
/// let mono_start = clock.monotonic_now();
/// clock.advance(std::time::Duration::from_secs(60));
/// assert_eq!((clock.now() - start).num_seconds(), 60);
/// assert_eq!(
///     clock.monotonic_now().saturating_duration_since(mono_start),
///     std::time::Duration::from_secs(60)
/// );
/// ```
#[derive(Debug, Clone)]
pub struct TestClock {
    now: Arc<Mutex<DateTime<Utc>>>,
    monotonic: Arc<AtomicU64>,
}

impl TestClock {
    /// Creates a frozen clock at `at`.
    pub fn frozen_at(at: DateTime<Utc>) -> Self {
        Self {
            now: Arc::new(Mutex::new(at)),
            monotonic: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns the current frozen instant.
    pub fn now(&self) -> DateTime<Utc> {
        *self.now.lock()
    }

    /// Returns the current monotonic reading.
    pub fn monotonic_now(&self) -> MonotonicInstant {
        MonotonicInstant(self.monotonic.load(Ordering::SeqCst))
    }

    /// Sets the current wall-clock instant.
    ///
    /// The monotonic reading is intentionally unchanged: it never moves
    /// backwards, and only [`advance`](Self::advance) moves it forward.
    pub fn set(&self, at: DateTime<Utc>) {
        *self.now.lock() = at;
    }

    /// Advances the clock by `by`, saturating at the representable maximum.
    ///
    /// Both the wall clock and the monotonic reading advance together.
    pub fn advance(&self, by: Duration) {
        let delta = chrono::Duration::from_std(by).unwrap_or(chrono::Duration::MAX);
        let nanos = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);

        // Why: hold the wall-clock lock while updating the monotonic counter so a
        // reader (which locks for wall time) can never observe the wall clock
        // advanced without the matching monotonic advance. `saturating_add`
        // prevents the counter from wrapping for extreme durations.
        let mut guard = self.now.lock();
        *guard = guard
            .checked_add_signed(delta)
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        let mut current = self.monotonic.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(nanos);
            match self.monotonic.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }
}

impl Clock for TestClock {
    fn now(&self) -> DateTime<Utc> {
        Self::now(self)
    }

    fn monotonic_now(&self) -> MonotonicInstant {
        Self::monotonic_now(self)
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

/// Returns the current epoch seconds from the system clock, ignoring any
/// scoped clock.
///
/// Use this at boundaries that genuinely have no clock (test fixtures,
/// convenience constructors); production code that can read time should own an
/// injectable [`Clock`] instead.
pub fn system_now_epoch_secs() -> u64 {
    Utc::now().timestamp().max(0) as u64
}

/// Returns the current epoch milliseconds from the system clock, ignoring any
/// scoped clock.
pub fn system_now_epoch_millis() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

/// Returns the monotonic reading from the scoped clock, or the system clock.
///
/// Use this instead of [`std::time::Instant::now`] for timeouts, leases, rate
/// limits, and backoff so tests can advance time with [`TestClock`].
pub fn monotonic_now() -> MonotonicInstant {
    try_clock()
        .map(|clock| clock.monotonic_now())
        .unwrap_or_else(system_monotonic)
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
    use proptest::prelude::*;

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

    #[test]
    fn monotonic_advance_saturates_at_u64_max() {
        let clock = TestClock::frozen_at(at(0));
        clock.advance(Duration::from_nanos(u64::MAX));
        clock.advance(Duration::from_secs(1));
        assert_eq!(clock.monotonic_now().as_nanos(), u64::MAX);
    }

    proptest! {
        // Security/parser properties get more than the default 256 cases.
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn arbitrary_advances_never_rewind_and_match_saturating_sum(
            steps in prop::collection::vec(0u64..=u64::MAX, 1..50),
        ) {
            let clock = TestClock::frozen_at(at(0));
            let mut previous = clock.monotonic_now();
            for step in steps {
                clock.advance(Duration::from_nanos(step));
                let current = clock.monotonic_now();
                prop_assert!(current >= previous);
                prop_assert_eq!(
                    current.as_nanos(),
                    previous.as_nanos().saturating_add(step)
                );
                previous = current;
            }
        }
    }

    #[test]
    fn monotonic_instant_arithmetic_is_checked_and_saturating() {
        let five = MonotonicInstant::ZERO + Duration::from_secs(5);
        assert_eq!(
            five.saturating_duration_since(MonotonicInstant::ZERO),
            Duration::from_secs(5)
        );
        assert_eq!(
            five - Duration::from_secs(2),
            MonotonicInstant::ZERO + Duration::from_secs(3)
        );
        assert_eq!(
            MonotonicInstant::ZERO - Duration::from_secs(1),
            MonotonicInstant::ZERO,
            "subtraction saturates at the origin"
        );
        assert!(MonotonicInstant::ZERO.checked_add(Duration::MAX).is_none());
        assert_eq!(
            (MonotonicInstant::ZERO + Duration::from_secs(2)).as_nanos(),
            2_000_000_000
        );
    }

    #[test]
    fn monotonic_advances_with_the_wall_clock_and_never_rewinds() {
        let clock = TestClock::frozen_at(at(1_000));
        let start = clock.monotonic_now();
        clock.advance(Duration::from_secs(5));
        assert_eq!(
            clock.monotonic_now().saturating_duration_since(start),
            Duration::from_secs(5)
        );

        // Setting the wall clock back must not rewind monotonic time.
        let before = clock.monotonic_now();
        clock.set(at(0));
        assert_eq!(clock.monotonic_now(), before);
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
