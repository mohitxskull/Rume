# Rume Benchmarks & Load Testing

This document summarizes Rume's reproducible benchmark and load-testing suites so contributors and evaluators can measure exact abstraction overhead over raw Axum and verify production-like workloads locally.

## 1. Hot-Path Criterion Micro-Benchmarks (`crates/core/benches/hot_path.rs`)

Measures in-process overhead of Rume's HTTP middleware, resilience primitives, and caching layers against bare `axum::Router`.

### Reproduce

```bash
cargo bench -p rume --bench hot_path --all-features -- \
  --warm-up-time 1 --measurement-time 2 --sample-size 100
```

Criterion reports the median with a 95% confidence interval for a sample size of
100; CI keeps the default `target/criterion` report as an artifact.

### Full-Stack Comparison

The same bench target also runs `full_stack/raw_axum_router` and
`full_stack/rume_pipeline`: one in-process `GET /orders/{id}` dispatched through a
bare Axum router versus the complete `Rume::new()` pipeline (observability and
request IDs, body limits, catch-panic, timeouts, health routes, routing). It is
compiled only with `--all-features` because it uses the testing extension.

### Measured Baseline

- **Hardware:** 11th Gen Intel(R) Core(TM) i5-1135G7 @ 2.40GHz (8 logical cores), Linux x86_64
- **Toolchain:** `rustc 1.96.1` (`--bench` optimized release profile)
- **Command:** `cargo bench -p rume --bench hot_path --all-features -- --warm-up-time 1 --measurement-time 2 --sample-size 100`
- **Statistics:** estimate with its 95% confidence interval from 100 samples (Criterion default analysis), recorded 2026-12-09 while the local container stack was running.

| Benchmark | Estimate [95% CI] | Notes |
|---|---:|---|
| `hot_path/raw_axum_router` | **2.56 µs** [2.39 – 2.74 µs] | Bare `axum::Router::new().route("/ping", ...)` (`oneshot`) |
| `hot_path/router_plus_observability_layer` | **11.36 µs** [10.66 – 12.01 µs] | `+8.80 µs` delta for `ObservabilityLayer` (W3C `traceparent` extraction, child span, `RequestId` injection) |
| `hot_path/circuit_breaker_try_acquire_closed` | **112.5 ns** [106.3 – 120.3 ns] | `CircuitBreaker::try_acquire` + `TrialPermit::complete_success` (`parking_lot::RwLock`, closed fast path) |
| `hot_path/rate_limiter_in_memory_check` | **892.5 ns** [754.2 ns – 1.122 µs] | Sharded in-memory sliding window (`parking_lot::RwLock`) with 32 seeded timestamps in window |
| `hot_path/tenant_scoped_cache_get_hit` | **1.174 µs** [1.097 – 1.251 µs] | `TenantScopedCache::get` hit (tenant prefixing + in-memory lookup + deserialization) |
| `hot_path/tenant_scoped_cache_set_overwrite` | **7.138 µs** [6.759 – 7.513 µs] | `TenantScopedCache::set` overwrite (tenant read lock + per-key `KeyLockGuard` + quota reservation + backend write) |
| `hot_path/singleflight_cache_64_concurrent_tasks` | **253.7 µs** [234.1 – 275.6 µs] | 64 concurrent Tokio tasks calling `Cache::remember` on the same cold key (~3.96 µs/task, single upstream compute) |
| `full_stack/raw_axum_router` | **3.59 µs** [3.29 – 3.92 µs] | One in-process `GET /orders/{id}` on a bare Axum router |
| `full_stack/rume_pipeline` | **28.87 µs** [26.78 – 31.33 µs] | Same request through the complete `Rume::new()` pipeline (observability, body limits, catch-panic, timeouts, health routes, routing) |

Numbers are machine- and load-dependent; compare runs on the same host, not across hosts.

## 2. Multi-Instance System Baseline (`workbench/multi-instance/benches/baseline.rs`)

Measures real TCP HTTP latency (Raw Axum vs. Rume Pipeline across concurrency tiers `[1, 8, 32, 64, 128]`), SQLite & PostgreSQL pool checkout, competing transactional outbox relays (`FOR UPDATE SKIP LOCKED`), and competing job workers with explicit SLA budgets.

The acceptance gates live in `baseline::acceptance_violations`, so they are
tested deterministically by `workbench/multi-instance/tests/performance_baseline.rs`
even when the wall-clock suite is not run. The suite itself is opt-in:

### Reproduce (requires Docker)

```bash
RUME_PERF_BASELINE=1 cargo test -p workbench --test performance_baseline
cargo bench -p workbench --bench baseline
```

## 2b. Full-Stack Instruction Counts (`crates/core/benches/full_stack_gungraun.rs`)

Gungraun/Callgrind instruction counts for the same raw Axum vs. full Rume pipeline
comparison. Instruction counts are deterministic, so they are comparable between
machines and suitable for regression tracking.

### Reproduce (requires Valgrind)

```bash
sudo apt-get install -y valgrind
cargo bench -p rume --bench full_stack_gungraun --all-features
```

CI runs this job as advisory (`continue-on-error`): a regression is reported but
does not block a merge until a committed baseline is adopted.

## 3. Goose Realistic 80/20 Load Testing (`benchmarks/load/`)

Standalone Rust [Goose](https://book.goose.rs) load harness (excluded from the root workspace so it adds zero dependencies to `rume`) targeting the live `workbench/multi-instance` Docker Compose stack (PostgreSQL + Redis + 2 Rume instances).

### Reproduce

1. Build and start the multi-instance stack:

```bash
cargo build --release -p workbench --bin workbench
docker compose -f workbench/multi-instance/docker-compose.yml up -d --build workbench-1
docker compose -f workbench/multi-instance/docker-compose.yml up -d
```

2. Run Goose (public health + organization read mix):

```bash
cargo run --release --manifest-path benchmarks/load/Cargo.toml -- \
  --host http://127.0.0.1:8081 \
  --users 64 \
  --hatch-rate 16 \
  --run-time 60s
```

3. For the full authenticated 80/20 tenant read/write + transactional outbox mix (`GET /api/v1/projects`, `GET /api/v1/projects/{id}/issues`, `POST /api/v1/projects/{id}/issues`), set:

```bash
RUME_BENCH_TENANT_ID="<tenant-id>" \
RUME_BENCH_BEARER_TOKEN="<bearer-token>" \
RUME_BENCH_PROJECT_ID="<project-id>" \
cargo run --release --manifest-path benchmarks/load/Cargo.toml -- \
  --host http://127.0.0.1:8081 \
  --users 64 \
  --hatch-rate 16 \
  --run-time 5m \
  --report-file benchmarks/load/report.html
```

4. Tear down when finished:

```bash
docker compose -f workbench/multi-instance/docker-compose.yml down --volumes --remove-orphans
```
