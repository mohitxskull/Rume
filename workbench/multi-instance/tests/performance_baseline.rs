use std::time::Duration;

#[path = "../benches/baseline.rs"]
mod baseline;

#[tokio::test]
async fn test_rume_production_benchmark_network_and_concurrent_load() {
    // Why: the measured load suite is wall-clock and needs a dedicated machine
    // plus Docker, so it stays opt-in. Without a baseline the test does not run a
    // synthetic passing suite (that would be green by construction); it reports
    // that it was skipped. The gate logic itself is covered by
    // `test_acceptance_gates_reject_a_degraded_suite` below.
    if std::env::var_os("RUME_PERF_BASELINE").is_none() {
        eprintln!(
            "skipping production load benchmark: set RUME_PERF_BASELINE=1 to run it \
             (needs Docker and a quiet machine)"
        );
        return;
    }
    let concurrencies = [1, 8, 32, 64];
    let results = baseline::run_full_production_suite(&concurrencies, 500).await;
    baseline::print_suite_report(&results);

    let violations = baseline::acceptance_violations(&results);
    assert!(
        violations.is_empty(),
        "benchmark acceptance violations: {violations:#?}"
    );
}

#[tokio::test]
async fn test_acceptance_gates_reject_a_degraded_suite() {
    // A passing sample must conform, and each degraded dimension must be
    // reported instead of silently passing.
    assert!(baseline::acceptance_violations(&baseline::passing_sample_suite()).is_empty());

    let mut degraded = baseline::passing_sample_suite();
    degraded.sqlite_db_stats.errors = 1;
    degraded.outbox_stats.throughput = 1.0;
    degraded.job_stats.p99 = Duration::from_secs(1);
    degraded.worker_runtime_stats.p50 = Duration::from_secs(1);
    degraded.environment.postgres_image = "postgres:15-alpine";
    let violations = baseline::acceptance_violations(&degraded);
    assert!(
        violations.len() >= 5,
        "each degraded gate must be reported: {violations:#?}"
    );
}
