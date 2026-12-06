//! `loom` model checks for the lock-free state handles in `rume_foundation`.
//!
//! Compiled only under `--cfg loom`:
//!
//! ```bash
//! RUSTFLAGS="--cfg loom" cargo test --release -p rume-foundation --test loom_state
//! ```
//!
//! The models are deliberately tiny (one operation per thread) so loom can
//! exhaust every interleaving instead of hitting its branch bound.

#![cfg(rume_loom)]

use std::sync::Arc;

use loom::thread;

use rume_foundation::state::{Availability, AvailabilityState, Lifecycle, LifecycleState};

/// Once draining, no concurrent writer may move availability back to
/// `Unknown`, `Live` or `Ready` (a detour through `Unknown` would re-open the
/// path to `Ready` and let an in-flight worker bypass drain).
#[test]
fn availability_never_regresses_after_drain() {
    loom::model(|| {
        let availability = Arc::new(Availability::new());

        let drain = {
            let availability = availability.clone();
            thread::spawn(move || availability.set(AvailabilityState::RefusingTraffic))
        };
        let ready = {
            let availability = availability.clone();
            thread::spawn(move || availability.set(AvailabilityState::Ready))
        };
        let unknown = {
            let availability = availability.clone();
            thread::spawn(move || availability.set(AvailabilityState::Unknown))
        };

        drain.join().expect("drain thread");
        ready.join().expect("ready thread");
        unknown.join().expect("unknown thread");

        assert_eq!(availability.state(), AvailabilityState::RefusingTraffic);
    });
}

/// `Broken` is the terminal availability state: a concurrent drain or ready
/// transition can never lower it.
#[test]
fn availability_broken_is_terminal() {
    loom::model(|| {
        let availability = Arc::new(Availability::new());

        let broken = {
            let availability = availability.clone();
            thread::spawn(move || availability.set(AvailabilityState::Broken))
        };
        let drain = {
            let availability = availability.clone();
            thread::spawn(move || availability.set(AvailabilityState::RefusingTraffic))
        };
        let ready = {
            let availability = availability.clone();
            thread::spawn(move || availability.set(AvailabilityState::Ready))
        };

        broken.join().expect("broken thread");
        drain.join().expect("drain thread");
        ready.join().expect("ready thread");

        assert_eq!(availability.state(), AvailabilityState::Broken);
    });
}

/// A concurrent observer of the lifecycle never sees a retrograde transition
/// while a single writer advances it monotonically.
#[test]
fn lifecycle_observes_monotonic_progress() {
    loom::model(|| {
        let lifecycle = Arc::new(Lifecycle::new());

        let reader = {
            let lifecycle = lifecycle.clone();
            thread::spawn(move || {
                let mut last = lifecycle.state() as u8;
                for _ in 0..3 {
                    let current = lifecycle.state() as u8;
                    assert!(
                        current >= last,
                        "lifecycle regressed from {last} to {current}"
                    );
                    last = current;
                }
            })
        };
        let writer = {
            let lifecycle = lifecycle.clone();
            thread::spawn(move || {
                for state in [
                    LifecycleState::Booted,
                    LifecycleState::Ready,
                    LifecycleState::Terminating,
                    LifecycleState::Terminated,
                ] {
                    lifecycle.set(state);
                }
            })
        };

        writer.join().expect("writer thread");
        reader.join().expect("reader thread");

        assert!(lifecycle.is_terminated());
    });
}
