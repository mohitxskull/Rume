//! Seeded fault injection for DST scenarios.
//!
//! Every decision is derived from one `StdRng` seeded by the DST seed, so a
//! scenario replays exactly for a given seed. No wall clock or hash-order
//! iteration is consulted here.

use std::collections::BTreeSet;
use std::time::Duration;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

/// Outcome of a write that may have committed before its acknowledgement was lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// The write definitely did not happen.
    Failed,
    /// The write definitely happened.
    Committed,
    /// The caller sees an error but the write may have committed (ambiguous timeout).
    Ambiguous,
}

/// Seeded source of latency, faults, clock skew and crash points.
pub struct FaultInjector {
    seed: u64,
    rng: StdRng,
}

impl FaultInjector {
    /// Creates an injector for `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            rng: StdRng::seed_from_u64(seed),
        }
    }

    /// The seed this injector was created from.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Returns `true` with `percent`% probability.
    pub fn percent(&mut self, percent: u64) -> bool {
        if percent == 0 {
            return false;
        }
        if percent >= 100 {
            return true;
        }
        self.rng.random_range(0..100) < percent
    }

    /// Returns a value in `0..n` (`n` must be non-zero).
    pub fn below(&mut self, n: usize) -> usize {
        assert!(n > 0, "below() requires a non-empty range");
        self.rng.random_range(0..n)
    }

    /// Picks one element of a non-empty slice.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// Shuffles a slice in place (Fisher-Yates driven by the seeded RNG).
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i + 1);
            items.swap(i, j);
        }
    }

    /// Simulated network/disk latency in milliseconds.
    pub fn latency(&mut self) -> Duration {
        Duration::from_millis(self.rng.random_range(0..=250))
    }

    /// Clock skew for one node in milliseconds, in `-300_000 ..= +300_000`.
    pub fn clock_skew_ms(&mut self) -> i64 {
        self.rng.random_range(-300_000..=300_000)
    }

    /// A sudden NTP step in milliseconds (positive or negative), if one happens.
    pub fn ntp_jump_ms(&mut self) -> Option<i64> {
        self.percent(10)
            .then(|| self.rng.random_range(-5_000..=5_000))
    }

    /// A partial partition: the returned nodes are cut off from the others.
    pub fn partition(&mut self, nodes: usize) -> BTreeSet<usize> {
        let mut cut = BTreeSet::new();
        for node in 0..nodes {
            if self.percent(40) {
                cut.insert(node);
            }
        }
        cut
    }

    /// Whether a random cache key should be evicted (simulated `maxmemory`).
    pub fn should_evict(&mut self) -> bool {
        self.percent(15)
    }

    /// Operation index at which a simulated crash aborts the worker, if any.
    pub fn crash_at(&mut self, operations: usize) -> Option<usize> {
        if operations == 0 || !self.percent(20) {
            return None;
        }
        Some(self.below(operations))
    }

    /// Outcome of a write given the configured pre/post-commit failure rates.
    pub fn write_outcome(
        &mut self,
        pre_commit_percent: u64,
        post_commit_percent: u64,
    ) -> WriteOutcome {
        if self.percent(pre_commit_percent) {
            WriteOutcome::Failed
        } else if self.percent(post_commit_percent) {
            WriteOutcome::Ambiguous
        } else {
            WriteOutcome::Committed
        }
    }
}
