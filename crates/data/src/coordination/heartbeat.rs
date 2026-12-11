//! Shared lease heartbeat guard for long-running durable work.
//!
//! [`LeaseHeartbeatGuard`] renews an owned lease in the background at one
//! third of its TTL. When renewal reports the lease lost it flips a watch
//! channel, and [`run_cancellable`] drops in-flight work instead of letting it
//! commit under a stale lease.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use rume_foundation::time::Clock;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Renews a lease and reports whether it is still held.
pub trait LeaseRenewer: Send + Sync + 'static {
    /// Transient renewal error type.
    type Error: std::fmt::Display + Send;

    /// Lease lifetime; renewal runs at one third of it.
    fn lease_ttl(&self) -> Duration;

    /// Attempts one renewal with the heartbeat's injected clock.
    ///
    /// `Ok(false)` means the lease was lost. The clock is passed explicitly
    /// because the renewal runs in a spawned task where a task-local clock
    /// would not be visible.
    fn renew(&self, clock: &dyn Clock) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

/// Background lease renewal guard.
///
/// Aborts its renewal task when dropped, so completed work never keeps
/// renewing a lease it no longer owns.
pub struct LeaseHeartbeatGuard {
    lost_rx: watch::Receiver<bool>,
    task: Option<JoinHandle<()>>,
}

impl LeaseHeartbeatGuard {
    /// Starts renewing `renewer`'s lease at one third of its TTL (minimum 50ms).
    ///
    /// A local deadline tracks the last confirmed renewal: if the lease can no
    /// longer be confirmed before it expires (unreachable store, hung RPC, or a
    /// TTL shorter than one interval), the guard reports loss so in-flight work
    /// is cancelled instead of running split-brain beside a reclaiming worker.
    pub fn spawn<R: LeaseRenewer>(renewer: R) -> Self {
        Self::spawn_with_clock(renewer, Arc::new(rume_foundation::time::SystemClock))
    }

    /// Starts renewing `renewer`'s lease with `clock` installed for the renewal task.
    pub fn spawn_with_clock<R: LeaseRenewer>(renewer: R, clock: Arc<dyn Clock>) -> Self {
        let ttl = renewer.lease_ttl();
        // Why: the interval must stay below the TTL even for very short leases,
        // or a tick would arrive after the server-side expiry.
        let interval = (ttl / 3).clamp(
            Duration::from_millis(1),
            (ttl / 2).max(Duration::from_millis(1)),
        );
        let (lost_tx, lost_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Consume the immediate first tick so the first renewal waits one interval.
            ticker.tick().await;
            let mut deadline = tokio::time::Instant::now() + ttl;
            loop {
                // Why: race the tick against the deadline. After a transient
                // error with less than one interval left, waiting for the next
                // tick would sleep past expiry before reporting loss.
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = tokio::time::sleep_until(deadline) => {
                        let _ = lost_tx.send(true);
                        tracing::warn!("lease expired before renewal; cancelling in-flight work");
                        break;
                    }
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    let _ = lost_tx.send(true);
                    tracing::warn!("lease expired before renewal; cancelling in-flight work");
                    break;
                }
                // Why: anchor the new deadline to when the RPC started, not to
                // when it returned. The server renewed at call start, so
                // `now() + ttl` would overrun the real expiry by the full RTT.
                let call_start = tokio::time::Instant::now();
                match tokio::time::timeout(remaining, renewer.renew(&*clock)).await {
                    Ok(Ok(true)) => {
                        deadline = call_start + ttl;
                    }
                    Ok(Ok(false)) => {
                        // Why: an explicit loss is final; signal cancellation before
                        // stopping so in-flight work is dropped, while transient
                        // renewal errors retry until the deadline.
                        let _ = lost_tx.send(true);
                        tracing::warn!("lease lost; cancelling in-flight work");
                        break;
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            error = %err,
                            "transient error renewing lease; retrying before the deadline"
                        );
                    }
                    Err(_) => {
                        // Why: a hung renewal RPC past the deadline means the lease
                        // may already be reclaimed; treat it as lost.
                        let _ = lost_tx.send(true);
                        tracing::warn!("lease renewal timed out; cancelling in-flight work");
                        break;
                    }
                }
            }
        });
        Self {
            lost_rx,
            task: Some(task),
        }
    }

    /// Returns a receiver that becomes `true` when the lease is lost.
    pub fn lost(&self) -> watch::Receiver<bool> {
        self.lost_rx.clone()
    }

    /// Whether the lease has already been reported lost.
    pub fn is_lost(&self) -> bool {
        *self.lost_rx.borrow()
    }

    /// Consumes the guard, returning its loss receiver and renewal task handle.
    ///
    /// The caller becomes responsible for aborting the task; the guard's own
    /// `Drop` no longer aborts it.
    pub fn into_parts(mut self) -> (watch::Receiver<bool>, Option<JoinHandle<()>>) {
        (self.lost_rx.clone(), self.task.take())
    }
}

impl Drop for LeaseHeartbeatGuard {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Runs `fut` unless `lost` reports lease loss first.
///
/// When the lease is lost, `fut` is dropped (cancelled) and `None` is
/// returned. A dropped sender (guard already gone) is not a loss.
pub async fn run_cancellable<F, T>(fut: F, lost: Option<&watch::Receiver<bool>>) -> Option<T>
where
    F: Future<Output = T>,
{
    let Some(rx) = lost else {
        return Some(fut.await);
    };
    let mut rx = rx.clone();
    if *rx.borrow() {
        return None;
    }
    tokio::pin!(fut);
    let lost = tokio::select! {
        biased;
        res = rx.wait_for(|&lost| lost) => res.is_ok(),
        outcome = &mut fut => return Some(outcome),
    };
    if lost { None } else { Some(fut.await) }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    #[derive(Clone)]
    struct FakeRenewer {
        ttl: Duration,
        results: Arc<std::sync::Mutex<Vec<Result<bool, &'static str>>>>,
        calls: Arc<AtomicUsize>,
    }

    impl FakeRenewer {
        fn new(results: Vec<Result<bool, &'static str>>) -> Self {
            Self {
                ttl: Duration::from_millis(150),
                results: Arc::new(std::sync::Mutex::new(results)),
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl LeaseRenewer for FakeRenewer {
        type Error = &'static str;

        fn lease_ttl(&self) -> Duration {
            self.ttl
        }

        fn renew(
            &self,
            _clock: &dyn Clock,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self.results.lock().unwrap().pop().unwrap_or(Ok(true));
            async move { next }
        }
    }

    #[tokio::test]
    async fn lease_loss_cancels_in_flight_work() {
        let guard = LeaseHeartbeatGuard::spawn(FakeRenewer::new(vec![Ok(false)]));
        let finished = Arc::new(AtomicUsize::new(0));
        let flag = Arc::clone(&finished);
        let lost = guard.lost();

        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            run_cancellable(
                async move {
                    std::future::pending::<()>().await;
                    flag.fetch_add(1, Ordering::SeqCst);
                },
                Some(&lost),
            ),
        )
        .await
        .expect("lease loss must cancel the pending work");

        assert!(outcome.is_none());
        assert_eq!(finished.load(Ordering::SeqCst), 0);
        assert!(guard.is_lost());
    }

    #[tokio::test]
    async fn transient_renewal_errors_retry_until_loss() {
        let renewer = FakeRenewer::new(vec![Ok(false), Err("blip"), Ok(true)]);
        let calls = Arc::clone(&renewer.calls);
        let guard = LeaseHeartbeatGuard::spawn(renewer);

        // Order is popped from the end: Ok(true), Err, Ok(false).
        let lost = guard.lost();
        let lost = tokio::time::timeout(Duration::from_secs(2), async move {
            let mut lost = lost;
            lost.wait_for(|&lost| lost).await.is_ok()
        })
        .await
        .expect("lease is eventually lost");
        assert!(lost);
        assert!(calls.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test]
    async fn completing_work_is_not_cancelled() {
        let outcome = run_cancellable(async { 7 }, None).await;
        assert_eq!(outcome, Some(7));
    }

    #[derive(Clone)]
    struct FailingRenewer {
        ttl: Duration,
    }

    impl LeaseRenewer for FailingRenewer {
        type Error = &'static str;

        fn lease_ttl(&self) -> Duration {
            self.ttl
        }

        async fn renew(&self, _clock: &dyn Clock) -> Result<bool, Self::Error> {
            Err("store unreachable")
        }
    }

    #[derive(Clone)]
    struct HungRenewer {
        ttl: Duration,
    }

    impl LeaseRenewer for HungRenewer {
        type Error = &'static str;

        fn lease_ttl(&self) -> Duration {
            self.ttl
        }

        fn renew(
            &self,
            _clock: &dyn Clock,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            std::future::pending()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unreachable_store_loses_the_lease_at_its_deadline() {
        let guard = LeaseHeartbeatGuard::spawn(FailingRenewer {
            ttl: Duration::from_millis(150),
        });
        let mut lost = guard.lost();

        let lost = tokio::time::timeout(Duration::from_secs(5), lost.wait_for(|&lost| lost))
            .await
            .expect("the local deadline must fire while renewals keep failing")
            .is_ok();
        assert!(lost);
        assert!(guard.is_lost());
    }

    #[tokio::test(start_paused = true)]
    async fn hung_renewal_rpc_loses_the_lease_at_its_deadline() {
        let guard = LeaseHeartbeatGuard::spawn(HungRenewer {
            ttl: Duration::from_millis(150),
        });
        let mut lost = guard.lost();

        let lost = tokio::time::timeout(Duration::from_secs(5), lost.wait_for(|&lost| lost))
            .await
            .expect("a hung renew must time out at the deadline")
            .is_ok();
        assert!(lost);
    }

    #[derive(Clone)]
    struct RttThenHungRenewer {
        ttl: Duration,
        rtt: Duration,
        calls: Arc<AtomicUsize>,
    }

    impl LeaseRenewer for RttThenHungRenewer {
        type Error = &'static str;

        fn lease_ttl(&self) -> Duration {
            self.ttl
        }

        fn renew(
            &self,
            _clock: &dyn Clock,
        ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
            let calls = Arc::clone(&self.calls);
            let rtt = self.rtt;
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    tokio::time::sleep(rtt).await;
                    Ok(true)
                } else {
                    std::future::pending::<Result<bool, &'static str>>().await
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn short_ttl_loses_the_lease_at_the_deadline_not_the_next_tick() {
        let ttl = Duration::from_millis(30);
        let guard = LeaseHeartbeatGuard::spawn(FailingRenewer { ttl });
        let started = tokio::time::Instant::now();
        let mut lost = guard.lost();

        let lost = tokio::time::timeout(Duration::from_secs(5), lost.wait_for(|&lost| lost))
            .await
            .expect("the deadline must fire for a TTL shorter than one old interval")
            .is_ok();
        assert!(lost);
        assert!(
            started.elapsed() <= ttl,
            "loss must be reported by the deadline, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_deadline_is_anchored_to_call_start_not_completion() {
        let ttl = Duration::from_millis(100);
        let guard = LeaseHeartbeatGuard::spawn(RttThenHungRenewer {
            ttl,
            rtt: Duration::from_millis(40),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let started = tokio::time::Instant::now();
        let mut lost = guard.lost();

        let lost = tokio::time::timeout(Duration::from_secs(5), lost.wait_for(|&lost| lost))
            .await
            .expect("the deadline must fire")
            .is_ok();
        assert!(lost);
        // interval = ttl/3, first renew starts there, RTT = 0.4 ttl. Anchoring to
        // completion would push the deadline to ~1.73 ttl.
        assert!(
            started.elapsed() <= ttl + ttl / 3 + Duration::from_millis(1),
            "the renewal RTT must not extend the deadline, took {:?}",
            started.elapsed()
        );
    }
    #[tokio::test]
    async fn heartbeat_renewal_receives_the_injected_clock() {
        struct ClockProbeRenewer {
            ttl: Duration,
            saw_clock: Arc<AtomicBool>,
            done: Arc<tokio::sync::Notify>,
        }

        impl LeaseRenewer for ClockProbeRenewer {
            type Error = &'static str;

            fn lease_ttl(&self) -> Duration {
                self.ttl
            }

            fn renew(
                &self,
                clock: &dyn Clock,
            ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
                // The injected clock is the one the heartbeat was built with.
                self.saw_clock
                    .store(clock.now().timestamp() == 1_000, Ordering::SeqCst);
                self.done.notify_waiters();
                async { Ok(true) }
            }
        }

        let saw_clock = Arc::new(AtomicBool::new(false));
        let done = Arc::new(tokio::sync::Notify::new());
        let clock: Arc<dyn Clock> = Arc::new(rume_foundation::time::TestClock::frozen_at(
            chrono::DateTime::<chrono::Utc>::from_timestamp(1_000, 0).expect("valid instant"),
        ));
        let guard = LeaseHeartbeatGuard::spawn_with_clock(
            ClockProbeRenewer {
                ttl: Duration::from_millis(60),
                saw_clock: Arc::clone(&saw_clock),
                done: Arc::clone(&done),
            },
            clock,
        );

        tokio::time::timeout(Duration::from_secs(2), done.notified())
            .await
            .expect("the heartbeat renewal must run");
        assert!(
            saw_clock.load(Ordering::SeqCst),
            "renewal must receive the injected clock inside the spawned heartbeat task"
        );
        drop(guard);
    }
}
