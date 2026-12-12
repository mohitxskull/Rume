//! DST harness: seed selection, reproducible failure reporting and scenario registry.

pub mod fault_injector;
pub mod scenarios_cache;
pub mod scenarios_jobs;
pub mod scenarios_leader;
pub mod scenarios_outbox;
pub mod scenarios_saga;
pub mod scenarios_turmoil;
pub mod scenarios_workflow;

use std::panic::{AssertUnwindSafe, catch_unwind};

/// Default number of seeds swept when `RUME_DST_SEEDS` is unset.
pub const DEFAULT_SEED_COUNT: u64 = 200;

/// Seeds selected by the environment.
///
/// - `RUME_DST_SEED=<n>` runs exactly that seed.
/// - otherwise `0..RUME_DST_SEEDS` (default [`DEFAULT_SEED_COUNT`]).
pub fn selected_seeds() -> Vec<u64> {
    if let Some(seed) = std::env::var("RUME_DST_SEED")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    {
        return vec![seed];
    }
    let count = std::env::var("RUME_DST_SEEDS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_SEED_COUNT);
    (0..count).collect()
}

/// Runs `scenario` once per selected seed, reporting the first invariant failure
/// with an exact reproduction command.
///
/// `scenario` must be deterministic in `seed` and assert its own invariants.
pub fn run_seeded<F>(test_name: &str, scenario: F)
where
    F: Fn(u64) + std::panic::UnwindSafe,
{
    for seed in selected_seeds() {
        let result = catch_unwind(AssertUnwindSafe(|| scenario(seed)));
        if let Err(payload) = result {
            let details = panic_message(&payload);
            panic!(
                "DST invariant failed! Reproduce with: RUME_DST_SEED={seed} cargo test -p rume --test dst -- {test_name}\n{details}"
            );
        }
    }
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

#[test]
fn fault_injector_is_deterministic_and_bounded() {
    let mut a = fault_injector::FaultInjector::new(7);
    let mut b = fault_injector::FaultInjector::new(7);
    assert_eq!(a.seed(), 7);
    for _ in 0..64 {
        assert_eq!(a.percent(37), b.percent(37));
        assert_eq!(a.below(9), b.below(9));
        assert_eq!(a.latency(), b.latency());
        assert_eq!(a.clock_skew_ms(), b.clock_skew_ms());
        assert_eq!(a.ntp_jump_ms(), b.ntp_jump_ms());
        assert_eq!(a.partition(4), b.partition(4));
        assert_eq!(a.should_evict(), b.should_evict());
        assert_eq!(a.crash_at(10), b.crash_at(10));
        assert_eq!(a.write_outcome(10, 10), b.write_outcome(10, 10));

        let mut left = [0usize, 1, 2, 3, 4];
        let mut right = left;
        a.shuffle(&mut left);
        b.shuffle(&mut right);
        assert_eq!(left, right);
    }
    assert!((0..=250).contains(&a.latency().as_millis()));
    assert!((-300_000..=300_000).contains(&a.clock_skew_ms()));
}

#[test]
fn dst_leader_election_fencing_monotonicity() {
    run_seeded(
        "dst_leader_election_fencing_monotonicity",
        scenarios_leader::run,
    );
}

#[test]
fn dst_cache_tag_invalidation_and_eviction() {
    run_seeded(
        "dst_cache_tag_invalidation_and_eviction",
        scenarios_cache::run,
    );
}

#[test]
fn dst_saga_crash_and_compensation() {
    run_seeded("dst_saga_crash_and_compensation", scenarios_saga::run);
}

#[test]
fn dst_jobs_split_brain_and_reap() {
    run_seeded("dst_jobs_split_brain_and_reap", scenarios_jobs::run);
    scenarios_jobs::assert_dead_letter_was_exercised();
}

#[test]
fn dst_workflow_crash_clock_skew_and_recovery() {
    run_seeded(
        "dst_workflow_crash_clock_skew_and_recovery",
        scenarios_workflow::run,
    );
}

#[test]
fn dst_outbox_relay_duplication_and_lease_loss() {
    run_seeded(
        "dst_outbox_relay_duplication_and_lease_loss",
        scenarios_outbox::run,
    );
}

#[test]
fn dst_turmoil_network_partitions_and_host_bounce() {
    run_seeded(
        "dst_turmoil_network_partitions_and_host_bounce",
        scenarios_turmoil::run,
    );
}
