//! Production Latency, Throughput & Concurrent Network Load Benchmark (REL-08)
//!
//! Measures and qualifies:
//! 1. Real HTTP Server over TCP: Raw Axum vs Rume Pipeline (with ObservabilityLayer,
//!    W3C TraceContext propagation, and RequestId injection).
//! 2. Concurrent network client load generation across concurrency tiers: [1, 8, 32, 64, 128].
//! 3. Physical Database Connection checkout and query execution (SELECT 1) under concurrency
//!    against SQLite and PostgreSQL.
//! 4. Competing Transactional Outbox Relays: Multiple concurrent relay instances simultaneously
//!    claiming and dispatching messages under FOR UPDATE SKIP LOCKED.
//! 5. Durable Job Worker Scheduling: Multiple concurrent workers competing for durable jobs,
//!    handling claims, lease tokens, and explicit acknowledgements.
//! 6. Explicit SLA budgets: 0% error rate, hard throughput minimums, and P95/P99 latency thresholds.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::routing::get;
use rume::app::ObservabilityLayer;
use rume::events::Event;
use rume::jobs::postgres::PostgresJobQueue;
use rume::jobs::{HeartbeatRegistry, Job, JobQueue, JobRegistry, JobWorker, RetryPolicy};
use rume::outbox::{OutboxMessage, OutboxRelay, OutboxRelayConfig, OutboxRepository};
use rume::persistence::backend::DatabaseBackend;
use rume::persistence::pool::DatabasePool;
use rume::testing::SqliteTestFixture;
use serde::{Deserialize, Serialize};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::ImageExt;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[derive(Debug, Clone)]
pub struct BenchmarkEnvironment {
    pub os: &'static str,
    pub arch: &'static str,
    pub logical_cores: usize,
    pub profile: &'static str,
    pub postgres_image: &'static str,
}

impl BenchmarkEnvironment {
    pub fn current() -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            logical_cores: std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(1),
            profile: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            postgres_image: "postgres:16-alpine",
        }
    }
}

#[derive(Debug, Default)]
pub struct InMemoryHeartbeatRegistry {
    heartbeats: std::sync::RwLock<std::collections::HashMap<String, Instant>>,
}

impl HeartbeatRegistry for InMemoryHeartbeatRegistry {
    fn record_heartbeat(
        &self,
        worker_id: &str,
        ttl: Duration,
    ) -> rume::module::BoxFuture<'_, Result<(), rume::jobs::JobError>> {
        let wid = worker_id.to_string();
        Box::pin(async move {
            let mut lock = self.heartbeats.write().unwrap();
            lock.insert(wid, Instant::now() + ttl);
            Ok(())
        })
    }

    fn is_alive(
        &self,
        worker_id: &str,
    ) -> rume::module::BoxFuture<'_, Result<bool, rume::jobs::JobError>> {
        let wid = worker_id.to_string();
        Box::pin(async move {
            let lock = self.heartbeats.read().unwrap();
            Ok(lock
                .get(&wid)
                .map(|exp| Instant::now() < *exp)
                .unwrap_or(false))
        })
    }

    fn reap_dead_workers(
        &self,
    ) -> rume::module::BoxFuture<'_, Result<Vec<String>, rume::jobs::JobError>> {
        Box::pin(async move {
            let mut lock = self.heartbeats.write().unwrap();
            let now = Instant::now();
            let mut dead = Vec::new();
            lock.retain(|id, exp| {
                if now >= *exp {
                    dead.push(id.clone());
                    false
                } else {
                    true
                }
            });
            Ok(dead)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkWorkerJob {
    pub id: String,
    pub delay_ms: u64,
}

impl Job for BenchmarkWorkerJob {
    const NAME: &'static str = "BenchmarkWorkerJob";
    fn idempotency_key(&self) -> Option<String> {
        Some(format!("idem-worker-{}", self.id))
    }
}

struct BenchmarkWorkerHandler {
    completed: Arc<AtomicUsize>,
    samples: Arc<std::sync::Mutex<Vec<Duration>>>,
    /// Enqueue instants keyed by job id, recorded immediately before enqueue.
    enqueued: Arc<std::sync::Mutex<std::collections::HashMap<String, Instant>>>,
}

impl rume::jobs::JobHandler<BenchmarkWorkerJob> for BenchmarkWorkerHandler {
    fn handle<'a>(
        &'a self,
        _ctx: &'a rume::jobs::JobContext,
        job: BenchmarkWorkerJob,
    ) -> rume::module::BoxFuture<'a, Result<(), rume::jobs::JobError>> {
        Box::pin(async move {
            let enqueued = self.enqueued.lock().unwrap().remove(&job.id);
            if job.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(job.delay_ms)).await;
            }
            if let Some(enqueued) = enqueued {
                self.samples.lock().unwrap().push(enqueued.elapsed());
            }
            self.completed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct LatencyStats {
    pub concurrency: usize,
    pub count: usize,
    pub elapsed: Duration,
    pub throughput: f64,
    pub p50: Duration,
    pub p95: Duration,
    pub p99: Duration,
    pub min: Duration,
    pub max: Duration,
    pub mean: Duration,
    pub errors: usize,
}

impl LatencyStats {
    pub fn compute(
        concurrency: usize,
        mut samples: Vec<Duration>,
        elapsed: Duration,
        errors: usize,
    ) -> Self {
        assert!(!samples.is_empty(), "samples must not be empty");
        samples.sort();
        let count = samples.len();
        let p50 = samples[count * 50 / 100];
        let p95 = samples[count * 95 / 100];
        let p99 = samples[count * 99 / 100];
        let min = samples[0];
        let max = samples[count - 1];
        let sum: Duration = samples.iter().sum();
        let mean = sum / count as u32;
        let throughput = if elapsed.as_secs_f64() > 0.0 {
            count as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };

        Self {
            concurrency,
            count,
            elapsed,
            throughput,
            p50,
            p95,
            p99,
            min,
            max,
            mean,
            errors,
        }
    }
}

// ------------------------------------------------------------------------------------------------
// HTTP Server Harness & Raw Client
// ------------------------------------------------------------------------------------------------

pub struct RunningServer {
    pub addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl RunningServer {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.handle.await;
    }
}

pub async fn spawn_http_server(router: Router) -> Result<RunningServer, std::io::Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(RunningServer {
        addr,
        shutdown_tx: Some(shutdown_tx),
        handle,
    })
}

/// A persistent HTTP/1.1 connection.
///
/// One TCP handshake serves every request, and each response body is consumed
/// completely (`Content-Length`, chunked, or until close) so the next response
/// starts at a known offset. A per-request `Connection: close` and a single
/// 512-byte read used to leave the remainder of the body unread and biased the
/// latency toward connection setup.
struct HttpConnection {
    stream: TcpStream,
    buffer: Vec<u8>,
}

enum BodyFraming {
    Length(usize),
    Chunked,
    UntilClose,
}

impl HttpConnection {
    async fn connect(addr: SocketAddr) -> Result<Self, std::io::Error> {
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            buffer: Vec::with_capacity(8 * 1024),
        })
    }

    async fn get(&mut self, addr: SocketAddr, path: &str) -> Result<Duration, std::io::Error> {
        let started = Instant::now();
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: keep-alive\r\nUser-Agent: rume-benchmark/0.1\r\n\r\n"
        );
        self.stream.write_all(request.as_bytes()).await?;
        self.stream.flush().await?;

        let (status, framing) = self.read_head().await?;
        if status != 200 {
            return Err(std::io::Error::other(format!(
                "non-200 HTTP response: {status}"
            )));
        }
        match framing {
            BodyFraming::Length(len) => self.discard(len).await?,
            BodyFraming::Chunked => self.discard_chunked().await?,
            BodyFraming::UntilClose => {
                let mut chunk = [0u8; 4096];
                while self.stream.read(&mut chunk).await? > 0 {}
            }
        }
        Ok(started.elapsed())
    }

    async fn fill(&mut self) -> Result<(), std::io::Error> {
        let mut chunk = [0u8; 4096];
        let read = self.stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed mid-response",
            ));
        }
        self.buffer.extend_from_slice(&chunk[..read]);
        Ok(())
    }

    async fn read_head(&mut self) -> Result<(u16, BodyFraming), std::io::Error> {
        let head_end = loop {
            if let Some(pos) = self
                .buffer
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                break pos;
            }
            self.fill().await?;
        };
        let head = std::str::from_utf8(&self.buffer[..head_end])
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?
            .to_string();
        self.buffer.drain(..head_end + 4);

        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or_default();
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "missing HTTP status code")
            })?;
        let mut length = None;
        let mut chunked = false;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse::<usize>().ok(),
                "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                    chunked = true;
                }
                _ => {}
            }
        }
        let framing = if chunked {
            BodyFraming::Chunked
        } else if let Some(len) = length {
            BodyFraming::Length(len)
        } else {
            BodyFraming::UntilClose
        };
        Ok((status, framing))
    }

    async fn discard(&mut self, len: usize) -> Result<(), std::io::Error> {
        while self.buffer.len() < len {
            self.fill().await?;
        }
        self.buffer.drain(..len);
        Ok(())
    }

    async fn read_line(&mut self) -> Result<String, std::io::Error> {
        let end = loop {
            if let Some(pos) = self.buffer.windows(2).position(|window| window == b"\r\n") {
                break pos;
            }
            self.fill().await?;
        };
        let line = String::from_utf8(self.buffer[..end].to_vec())
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        self.buffer.drain(..end + 2);
        Ok(line)
    }

    async fn discard_chunked(&mut self) -> Result<(), std::io::Error> {
        loop {
            let line = self.read_line().await?;
            let size = usize::from_str_radix(line.split(';').next().unwrap_or("0").trim(), 16)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            if size == 0 {
                // Trailer section ends with an empty line.
                while !self.read_line().await?.is_empty() {}
                return Ok(());
            }
            self.discard(size).await?;
            self.discard(2).await?; // trailing CRLF
        }
    }
}

fn spawn_worker(
    addr: SocketAddr,
    requests: usize,
) -> tokio::task::JoinHandle<(Vec<Duration>, usize)> {
    tokio::spawn(async move {
        let mut connection = match HttpConnection::connect(addr).await {
            Ok(connection) => connection,
            Err(_) => return (Vec::new(), requests),
        };
        let mut worker_samples = Vec::with_capacity(requests);
        let mut errors = 0;
        for _ in 0..requests {
            match connection.get(addr, "/bench").await {
                Ok(duration) => worker_samples.push(duration),
                Err(_) => errors += 1,
            }
        }
        (worker_samples, errors)
    })
}

pub async fn run_concurrent_network_benchmark(
    addr: SocketAddr,
    total_requests: usize,
    concurrency: usize,
) -> LatencyStats {
    assert!(concurrency > 0, "concurrency must be non-zero");
    let requests_per_worker = total_requests / concurrency;
    let remainder = total_requests % concurrency;
    let start = Instant::now();

    // Distribute the remainder over the first `r` workers so exactly
    // `total_requests` requests execute (the old loop silently dropped them).
    let mut handles = Vec::with_capacity(concurrency);
    for worker in 0..concurrency {
        let requests = requests_per_worker + usize::from(worker < remainder);
        handles.push(spawn_worker(addr, requests));
    }

    let mut all_samples = Vec::with_capacity(total_requests);
    let mut total_errors = 0;
    for handle in handles {
        let (worker_samples, worker_errors) = handle.await.expect("worker task failed");
        all_samples.extend(worker_samples);
        total_errors += worker_errors;
    }

    let elapsed = start.elapsed();
    if all_samples.is_empty() {
        all_samples.push(elapsed);
    }
    LatencyStats::compute(concurrency, all_samples, elapsed, total_errors)
}

pub async fn warmup_server(addr: SocketAddr, warmup_requests: usize) {
    let Ok(mut connection) = HttpConnection::connect(addr).await else {
        return;
    };
    for _ in 0..warmup_requests {
        let _ = connection.get(addr, "/bench").await;
    }
}

// ------------------------------------------------------------------------------------------------
// Physical Database Checkout & Query Benchmark
// ------------------------------------------------------------------------------------------------

pub async fn run_physical_database_benchmark<B: DatabaseBackend>(
    pool: &DatabasePool<B>,
    total_queries: usize,
    concurrency: usize,
) -> LatencyStats {
    // Warm up all pooled physical connections concurrently so that TCP handshake/fork latency does not skew steady-state
    let mut warmup_handles = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let p = pool.clone();
        warmup_handles.push(tokio::spawn(async move {
            let _ = p.query_scalar("SELECT 1 AS probe").await;
        }));
    }
    for h in warmup_handles {
        let _ = h.await;
    }

    let queries_per_worker = total_queries / concurrency;
    let start = Instant::now();
    let mut handles = Vec::with_capacity(concurrency);

    for _ in 0..concurrency {
        let pool_clone = pool.clone();
        handles.push(tokio::spawn(async move {
            let mut samples = Vec::with_capacity(queries_per_worker);
            let mut errors = 0;
            for _ in 0..queries_per_worker {
                let t0 = Instant::now();
                match pool_clone.query_scalar("SELECT 1 AS probe").await {
                    Ok(Some(v)) if v == "1" => {
                        samples.push(t0.elapsed());
                    }
                    _ => {
                        errors += 1;
                    }
                }
            }
            (samples, errors)
        }));
    }

    let mut all_samples = Vec::with_capacity(total_queries);
    let mut total_errors = 0;
    for handle in handles {
        let (worker_samples, worker_errors) = handle.await.expect("db worker panic");
        all_samples.extend(worker_samples);
        total_errors += worker_errors;
    }

    let elapsed = start.elapsed();
    LatencyStats::compute(concurrency, all_samples, elapsed, total_errors)
}

// ------------------------------------------------------------------------------------------------
// Competing Transactional Outbox Relays Benchmark
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchEvent {
    id: String,
    metric: usize,
}

impl Event for BenchEvent {
    const TYPE: &'static str = "bench.event";
}

pub async fn run_competing_outbox_relays_benchmark<B: DatabaseBackend + OutboxRepository>(
    pool: Arc<DatabasePool<B>>,
    event_count: usize,
    batch_size: usize,
    num_competing_relays: usize,
) -> LatencyStats {
    // Populate outbox messages
    for i in 0..event_count {
        let evt = BenchEvent {
            id: format!("bench-outbox-{i}"),
            metric: i,
        };
        let msg = OutboxMessage::from_event(&evt).expect("create outbox message");
        pool.save(msg).await.expect("save outbox message");
    }

    let published_counter = Arc::new(AtomicUsize::new(0));
    let start = Instant::now();
    let mut handles = Vec::with_capacity(num_competing_relays);

    for _ in 0..num_competing_relays {
        let pool_clone = Arc::clone(&pool);
        let published_ref = Arc::clone(&published_counter);

        let relay_config = OutboxRelayConfig {
            lease_duration_ms: 10000,
            batch_size,
            poll_interval: Duration::from_millis(5),
            max_retries: 3,
            ..Default::default()
        };

        let relay = OutboxRelay::new(pool_clone, |_msg: &OutboxMessage| async { Ok(()) })
            .with_config(relay_config);

        handles.push(tokio::spawn(async move {
            let mut batch_samples = Vec::new();
            let mut errors = 0;

            while published_ref.load(Ordering::SeqCst) < event_count {
                let t0 = Instant::now();
                match relay.poll_and_dispatch(batch_size).await {
                    Ok(res) => {
                        if res.published > 0 {
                            // One measured sample per poll: per-item latency is
                            // not observable from outside the relay, so the
                            // report labels this as batch latency instead of
                            // fabricating identical per-item values.
                            batch_samples.push(t0.elapsed());
                            published_ref.fetch_add(res.published, Ordering::SeqCst);
                        } else {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    }
                    Err(_) => {
                        errors += 1;
                    }
                }
            }
            (batch_samples, errors)
        }));
    }

    let mut all_samples = Vec::with_capacity(event_count);
    let mut total_errors = 0;
    for handle in handles {
        let (samples, errs) = handle.await.expect("relay panic");
        all_samples.extend(samples);
        total_errors += errs;
    }

    let elapsed = start.elapsed();
    let final_published = published_counter.load(Ordering::SeqCst);
    let missing = event_count.saturating_sub(final_published);

    if all_samples.is_empty() {
        all_samples.push(elapsed);
    }

    LatencyStats::compute(
        num_competing_relays,
        all_samples,
        elapsed,
        total_errors + missing,
    )
}

// ------------------------------------------------------------------------------------------------
// Durable Job Worker Scheduling & Ack under Concurrency
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchDurableJob {
    id: String,
}

impl Job for BenchDurableJob {
    const NAME: &'static str = "bench.durable.job";

    fn retry_policy(&self) -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            initial_backoff_ms: 50,
            max_backoff_ms: 200,
            backoff_factor: 2.0,
        }
    }
}

pub async fn run_durable_job_worker_benchmark(
    queue: Arc<PostgresJobQueue>,
    job_count: usize,
    worker_concurrency: usize,
) -> LatencyStats {
    // 1. Enqueue durable jobs into PostgreSQL
    for i in 0..job_count {
        queue
            .enqueue(BenchDurableJob {
                id: format!("bench-job-{i}"),
            })
            .await
            .expect("enqueue durable job");
    }

    let completed_counter = Arc::new(AtomicUsize::new(0));
    let start = Instant::now();
    let mut handles = Vec::with_capacity(worker_concurrency);

    // 2. Launch competing workers
    for worker_idx in 0..worker_concurrency {
        let queue_clone = Arc::clone(&queue);
        let completed_ref = Arc::clone(&completed_counter);
        let _worker_name = format!("worker-conc-{worker_idx}");

        handles.push(tokio::spawn(async move {
            let mut job_samples = Vec::new();
            let mut errors = 0;

            while completed_ref.load(Ordering::SeqCst) < job_count {
                let t0 = Instant::now();
                match queue_clone.dequeue().await {
                    Ok(Some(job)) => {
                        let token = match job.lease_token.as_deref() {
                            Some(t) => t,
                            None => {
                                errors += 1;
                                continue;
                            }
                        };
                        // Simulate fast work and acknowledge
                        match queue_clone.ack(&job.id, token).await {
                            Ok(()) => {
                                job_samples.push(t0.elapsed());
                                completed_ref.fetch_add(1, Ordering::SeqCst);
                            }
                            Err(_) => errors += 1,
                        }
                    }
                    Ok(None) => {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Err(_) => {
                        errors += 1;
                    }
                }
            }
            (job_samples, errors)
        }));
    }

    let mut all_samples = Vec::with_capacity(job_count);
    let mut total_errors = 0;
    for handle in handles {
        let (samples, errs) = handle.await.expect("worker panic");
        all_samples.extend(samples);
        total_errors += errs;
    }

    let elapsed = start.elapsed();
    let final_completed = completed_counter.load(Ordering::SeqCst);
    let missing = job_count.saturating_sub(final_completed);

    if all_samples.is_empty() {
        all_samples.push(elapsed);
    }

    LatencyStats::compute(
        worker_concurrency,
        all_samples,
        elapsed,
        total_errors + missing,
    )
}

pub async fn run_full_job_worker_benchmark(
    pg_pool: sqlx::PgPool,
    queue: Arc<PostgresJobQueue>,
    job_count: usize,
    worker_count: usize,
) -> LatencyStats {
    let completed_counter = Arc::new(AtomicUsize::new(0));
    let samples = Arc::new(std::sync::Mutex::new(Vec::with_capacity(job_count)));
    let enqueued = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    let mut registry = JobRegistry::new();
    registry.register(BenchmarkWorkerHandler {
        completed: Arc::clone(&completed_counter),
        samples: Arc::clone(&samples),
        enqueued: Arc::clone(&enqueued),
    });
    let registry = Arc::new(registry);

    let heartbeat_registry: Arc<dyn HeartbeatRegistry> =
        Arc::new(InMemoryHeartbeatRegistry::default());

    let mut worker_handles = Vec::with_capacity(worker_count);
    for idx in 0..worker_count {
        let worker_id = format!("job-worker-{idx}");
        let worker =
            JobWorker::with_concurrency_limit(Arc::clone(&queue), Arc::clone(&registry), 4)
                .with_worker_id(worker_id)
                .with_heartbeat(
                    Arc::clone(&heartbeat_registry),
                    Duration::from_secs(30),
                    Duration::from_millis(500),
                );
        worker_handles.push(worker.start());
    }

    let start = Instant::now();

    // Enqueue typed jobs with idempotency keys. The enqueue instant is taken
    // per job immediately before the call, never once before the loop.
    for i in 0..job_count {
        let id = format!("runtime-job-{i}");
        enqueued.lock().unwrap().insert(id.clone(), Instant::now());
        queue
            .enqueue(BenchmarkWorkerJob { id, delay_ms: 0 })
            .await
            .expect("enqueue runtime job");
    }

    // Await completion of all jobs with timeout
    let deadline = Instant::now() + Duration::from_secs(15);
    while completed_counter.load(Ordering::SeqCst) < job_count && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let elapsed = start.elapsed();

    // Gracefully shutdown all worker instances
    for handle in worker_handles {
        let _ = handle.shutdown(Duration::from_secs(5)).await;
    }

    // Reconcile persisted database state in PostgreSQL
    let row: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM rume_jobs WHERE name = 'BenchmarkWorkerJob' AND status = 'completed'",
    )
    .fetch_one(&pg_pool)
    .await
    .expect("query completed jobs in pg");

    let completed_in_db = row.0 as usize;
    assert_eq!(
        completed_in_db, job_count,
        "persisted completed jobs in database must reconcile exactly with job_count"
    );

    let mut collected_samples = samples.lock().unwrap().clone();
    if collected_samples.is_empty() {
        collected_samples.push(elapsed);
    }
    let errors = job_count.saturating_sub(completed_in_db);

    LatencyStats::compute(worker_count, collected_samples, elapsed, errors)
}

// ------------------------------------------------------------------------------------------------
// Unified Production Benchmark Runner & Reporting
// ------------------------------------------------------------------------------------------------

pub struct BenchmarkSuiteResult {
    pub environment: BenchmarkEnvironment,
    pub concurrency_results: Vec<(usize, LatencyStats, LatencyStats)>,
    pub sqlite_db_stats: LatencyStats,
    pub postgres_db_stats: Option<LatencyStats>,
    pub outbox_stats: LatencyStats,
    pub job_stats: LatencyStats,
    pub worker_runtime_stats: LatencyStats,
}

pub async fn run_full_production_suite(
    concurrencies: &[usize],
    requests_per_tier: usize,
) -> BenchmarkSuiteResult {
    // 1. Start real Raw Axum TCP server
    let raw_router = Router::new().route("/bench", get(|| async { "pong" }));
    let raw_server = spawn_http_server(raw_router)
        .await
        .expect("spawn raw axum server");
    warmup_server(raw_server.addr, 100).await;

    // 2. Start real Rume HTTP pipeline TCP server
    let rume_router = Router::new()
        .route("/bench", get(|| async { "pong" }))
        .layer(ObservabilityLayer::new());
    let rume_server = spawn_http_server(rume_router)
        .await
        .expect("spawn rume server");
    warmup_server(rume_server.addr, 100).await;

    let mut concurrency_results = Vec::new();

    for &c in concurrencies {
        let raw_stats =
            run_concurrent_network_benchmark(raw_server.addr, requests_per_tier, c).await;
        let rume_stats =
            run_concurrent_network_benchmark(rume_server.addr, requests_per_tier, c).await;
        concurrency_results.push((c, raw_stats, rume_stats));
    }

    raw_server.shutdown().await;
    rume_server.shutdown().await;

    // 3. Physical SQLite Database Benchmark
    let sqlite_fixture = SqliteTestFixture::create()
        .await
        .expect("create sqlite fixture");
    let sqlite_db_stats = run_physical_database_benchmark(sqlite_fixture.pool(), 1_000, 16).await;

    // 4. PostgreSQL Database, Competing Outbox Relays, and Durable Job Workers
    let pg_node = Postgres::default()
        .with_tag("16-alpine")
        .start()
        .await
        .expect("start postgres container");

    let pg_host = pg_node.get_host().await.expect("pg host");
    let pg_port = pg_node.get_host_port_ipv4(5432).await.expect("pg port");
    let pg_url = format!("postgres://postgres:postgres@{pg_host}:{pg_port}/postgres");

    let pg_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(20)
        .connect(&pg_url)
        .await
        .expect("connect pg pool");

    let pg_backend = rume::persistence::postgres::PostgresBackend::from_pool(pg_pool.clone());
    let migrator = rume::persistence::migration::Migrator::new()
        .with_rume_core(rume::persistence::SqlDialect::Postgres);
    migrator
        .run_pending(&pg_backend)
        .await
        .expect("run core postgres migrations");

    let pg_db_config =
        rume::persistence::config::DatabaseConfig::new(&pg_url).with_max_connections(20);
    let pg_db_pool = Arc::new(DatabasePool::new(pg_backend, pg_db_config));

    // Measure physical checkout against PostgreSQL
    let postgres_db_stats = Some(run_physical_database_benchmark(&pg_db_pool, 1_000, 16).await);

    // 5. Competing Outbox Relays (4 competing relays)
    let outbox_stats =
        run_competing_outbox_relays_benchmark(Arc::clone(&pg_db_pool), 300, 25, 4).await;

    // 6. Durable Job Worker Benchmark (8 competing tasks on PostgresJobQueue)
    let job_queue = Arc::new(
        PostgresJobQueue::connect_and_migrate(pg_pool.clone())
            .await
            .expect("job queue init schema"),
    );
    let job_stats = run_durable_job_worker_benchmark(Arc::clone(&job_queue), 300, 8).await;

    // 7. Full JobWorker Runtime Benchmark (8 distinct workers, handlers, heartbeats, acks, DB reconciliation)
    let worker_runtime_stats = run_full_job_worker_benchmark(pg_pool, job_queue, 200, 8).await;

    sqlite_fixture.close().await.expect("close sqlite fixture");

    BenchmarkSuiteResult {
        environment: BenchmarkEnvironment::current(),
        concurrency_results,
        sqlite_db_stats,
        postgres_db_stats,
        outbox_stats,
        job_stats,
        worker_runtime_stats,
    }
}

pub fn format_dur(d: Duration) -> String {
    let micros = d.as_micros();
    if micros < 1000 {
        format!("{micros} µs")
    } else {
        format!("{:.3} ms", d.as_secs_f64() * 1000.0)
    }
}

fn signed_delta(measured: Duration, baseline: Duration) -> i128 {
    measured.as_nanos() as i128 - baseline.as_nanos() as i128
}

fn format_signed_nanos(nanos: i128) -> String {
    let sign = if nanos < 0 { "-" } else { "+" };
    format!(
        "{sign}{}",
        format_dur(Duration::from_nanos(nanos.unsigned_abs() as u64))
    )
}

/// Prints the suite report and returns `true` only when every budget and SLA
/// predicate passed.
pub fn print_suite_report(results: &BenchmarkSuiteResult) -> bool {
    println!();
    println!(
        "=========================================================================================================="
    );
    println!(
        "                           RUME PRODUCTION QUALIFICATION BENCHMARK (REL-08)                               "
    );
    println!(
        "=========================================================================================================="
    );
    println!(
        " Environment: OS={} | Arch={} | Cores={} | Profile={} | Postgres={}",
        results.environment.os,
        results.environment.arch,
        results.environment.logical_cores,
        results.environment.profile,
        results.environment.postgres_image
    );
    println!(
        "=========================================================================================================="
    );
    println!(
        " 1. REAL TCP HTTP SERVER OVERHEAD ACROSS CONCURRENCY TIERS                                                "
    );
    println!(
        "----------------------------------------------------------------------------------------------------------"
    );
    println!(
        " Conc  Engine          Reqs    Throughput       P50          P95          P99         Mean     Errors "
    );
    println!(
        "----------------------------------------------------------------------------------------------------------"
    );

    let mut tiers_ok = true;
    for (c, raw, rume) in &results.concurrency_results {
        println!(
            " {:<4}  Raw Axum     {:>6}  {:>9.0} r/s  {:>11}  {:>11}  {:>11}  {:>11}  {:>6}",
            c,
            raw.count,
            raw.throughput,
            format_dur(raw.p50),
            format_dur(raw.p95),
            format_dur(raw.p99),
            format_dur(raw.mean),
            raw.errors
        );
        println!(
            " {:<4}  Rume Pipeline{:>6}  {:>9.0} r/s  {:>11}  {:>11}  {:>11}  {:>11}  {:>6}",
            c,
            rume.count,
            rume.throughput,
            format_dur(rume.p50),
            format_dur(rume.p95),
            format_dur(rume.p99),
            format_dur(rume.mean),
            rume.errors
        );

        let p50_delta = signed_delta(rume.p50, raw.p50);
        let mean_delta = signed_delta(rume.mean, raw.mean);

        let budget = if cfg!(debug_assertions) {
            Duration::from_micros(((*c as u64) * 80) + 300)
        } else if *c <= 8 {
            Duration::from_micros(250)
        } else {
            Duration::from_micros(500)
        };
        let budget_nanos = budget.as_nanos() as i128;
        // A relative floor: the observability layer may not halve throughput.
        let throughput_floor = raw.throughput * 0.5;
        let p50_ok = p50_delta <= budget_nanos;
        let mean_ok = mean_delta <= budget_nanos;
        let errors_ok = raw.errors == 0 && rume.errors == 0;
        let throughput_ok = rume.throughput >= throughput_floor;
        let conformance = p50_ok && mean_ok && errors_ok && throughput_ok;
        tiers_ok &= conformance;

        println!(
            "       Overhead:                  P50 Delta: {:>9} | Mean Delta: {:>9} | Conformance: {} (<{})",
            format_signed_nanos(p50_delta),
            format_signed_nanos(mean_delta),
            if conformance { "PASS" } else { "FAIL" },
            format_dur(budget)
        );
        println!(
            "----------------------------------------------------------------------------------------------------------"
        );
    }

    println!();
    println!(" 2. PHYSICAL DATABASE CONNECTION CHECKOUT & QUERY EXECUTION (SELECT 1)");
    println!(
        "----------------------------------------------------------------------------------------------------------"
    );
    println!(
        "  SQLite:     Queries: {} (concurrency: {}) | Throughput: {:.0} queries/sec | Errors: {}",
        results.sqlite_db_stats.count,
        results.sqlite_db_stats.concurrency,
        results.sqlite_db_stats.throughput,
        results.sqlite_db_stats.errors
    );
    if let Some(ref pg) = results.postgres_db_stats {
        println!(
            "  PostgreSQL: Queries: {} (concurrency: {}) | Throughput: {:.0} queries/sec | Errors: {}",
            pg.count, pg.concurrency, pg.throughput, pg.errors
        );
        println!(
            "  PostgreSQL P50: {}, P95: {}, P99: {}, Mean: {}",
            format_dur(pg.p50),
            format_dur(pg.p95),
            format_dur(pg.p99),
            format_dur(pg.mean)
        );
    }

    println!();
    println!(" 3. COMPETING TRANSACTIONAL OUTBOX RELAYS THROUGHPUT");
    println!(
        "----------------------------------------------------------------------------------------------------------"
    );
    println!(
        "  Messages: {} | Relays: {} | Throughput: {:.0} msg/sec | Errors: {}",
        results.outbox_stats.count,
        results.outbox_stats.concurrency,
        results.outbox_stats.throughput,
        results.outbox_stats.errors
    );
    println!(
        "  Per-Batch P50: {}, P95: {}, P99: {}, Mean: {}",
        format_dur(results.outbox_stats.p50),
        format_dur(results.outbox_stats.p95),
        format_dur(results.outbox_stats.p99),
        format_dur(results.outbox_stats.mean)
    );

    println!();
    println!(" 4. DURABLE JOB QUEUE CONCURRENT CLAIM & ACKNOWLEDGEMENT");
    println!(
        "----------------------------------------------------------------------------------------------------------"
    );
    println!(
        "  Jobs: {} | Tasks: {} | Throughput: {:.0} jobs/sec | Errors: {}",
        results.job_stats.count,
        results.job_stats.concurrency,
        results.job_stats.throughput,
        results.job_stats.errors
    );
    println!(
        "  Per-Job P50: {}, P95: {}, P99: {}, Mean: {}",
        format_dur(results.job_stats.p50),
        format_dur(results.job_stats.p95),
        format_dur(results.job_stats.p99),
        format_dur(results.job_stats.mean)
    );

    println!();
    println!(
        " 5. FULL JOBWORKER RUNTIME (8 WORKERS, TYPED HANDLERS, HEARTBEATS, DB RECONCILIATION)"
    );
    println!(
        "----------------------------------------------------------------------------------------------------------"
    );
    println!(
        "  Jobs: {} | Workers: {} | Throughput: {:.0} jobs/sec | Errors: {}",
        results.worker_runtime_stats.count,
        results.worker_runtime_stats.concurrency,
        results.worker_runtime_stats.throughput,
        results.worker_runtime_stats.errors
    );
    println!(
        "  Per-Job P50: {}, P95: {}, P99: {}, Mean: {}",
        format_dur(results.worker_runtime_stats.p50),
        format_dur(results.worker_runtime_stats.p95),
        format_dur(results.worker_runtime_stats.p99),
        format_dur(results.worker_runtime_stats.mean)
    );

    let database_ok = results.sqlite_db_stats.errors == 0
        && results.sqlite_db_stats.count > 0
        && results
            .postgres_db_stats
            .as_ref()
            .is_none_or(|pg| pg.errors == 0 && pg.count > 0);
    let outbox_ok = results.outbox_stats.errors == 0 && results.outbox_stats.count > 0;
    let jobs_ok = results.job_stats.errors == 0 && results.job_stats.count > 0;
    let workers_ok =
        results.worker_runtime_stats.errors == 0 && results.worker_runtime_stats.count > 0;

    println!(
        "=========================================================================================================="
    );
    println!("  Check summary:");
    println!(
        "    HTTP overhead tiers : {}",
        if tiers_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "    Database queries    : {}",
        if database_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "    Outbox relays       : {}",
        if outbox_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "    Durable jobs        : {}",
        if jobs_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "    Worker runtime      : {}",
        if workers_ok { "PASS" } else { "FAIL" }
    );

    let all_ok = tiers_ok && database_ok && outbox_ok && jobs_ok && workers_ok;
    println!(
        "=========================================================================================================="
    );
    if all_ok {
        println!(
            "  [PASS] ALL REL-08 PRODUCTION QUALIFICATION CRITERIA CONFORM TO BUDGET & SLA TARGETS                    "
        );
    } else {
        println!(
            "  [FAIL] REL-08 PRODUCTION QUALIFICATION CRITERIA EXCEEDED BUDGET OR SLA TARGETS                         "
        );
    }
    println!(
        "=========================================================================================================="
    );
    println!();
    all_ok
}

/// A synthetic suite result that meets every acceptance gate.
///
/// Why: the wall-clock load run is opt-in (it needs a dedicated machine and
/// Docker), but the gate logic itself must never be silently skipped. The test
/// evaluates this result deterministically when `RUME_PERF_BASELINE` is unset.
pub fn passing_sample_suite() -> BenchmarkSuiteResult {
    fn stats(throughput: f64, p50_ms: u64, p95_ms: u64, p99_ms: u64) -> LatencyStats {
        LatencyStats {
            concurrency: 1,
            count: 100,
            elapsed: Duration::from_secs(1),
            throughput,
            p50: Duration::from_millis(p50_ms),
            p95: Duration::from_millis(p95_ms),
            p99: Duration::from_millis(p99_ms),
            min: Duration::from_micros(1),
            max: Duration::from_millis(p99_ms),
            mean: Duration::from_millis(p50_ms),
            errors: 0,
        }
    }

    BenchmarkSuiteResult {
        environment: BenchmarkEnvironment {
            os: "test",
            arch: "test",
            logical_cores: 1,
            profile: "test",
            postgres_image: "postgres:16-alpine",
        },
        // One entry per tier the production runner is normally invoked with.
        concurrency_results: vec![
            (1, stats(2_000.0, 1, 2, 3), stats(2_000.0, 2, 3, 4)),
            (8, stats(2_000.0, 1, 2, 3), stats(2_000.0, 2, 6, 7)),
            (32, stats(2_000.0, 1, 2, 3), stats(2_000.0, 2, 12, 14)),
            (64, stats(2_000.0, 1, 2, 3), stats(2_000.0, 2, 24, 28)),
            (128, stats(2_000.0, 1, 2, 3), stats(2_000.0, 2, 50, 60)),
        ],
        sqlite_db_stats: stats(1_000.0, 1, 2, 3),
        postgres_db_stats: Some(stats(1_000.0, 1, 2, 3)),
        outbox_stats: stats(1_000.0, 1, 2, 3),
        job_stats: stats(1_000.0, 1, 2, 3),
        worker_runtime_stats: stats(1_000.0, 1, 2, 3),
    }
}

/// Evaluates every production acceptance gate, returning one message per
/// violation. An empty vector means the suite conforms.
pub fn acceptance_violations(results: &BenchmarkSuiteResult) -> Vec<String> {
    fn errors(label: &str, actual: usize, violations: &mut Vec<String>) {
        if actual != 0 {
            violations.push(format!("{label} error rate must be 0.0%, got {actual}"));
        }
    }

    fn throughput(label: &str, actual: f64, minimum: f64, violations: &mut Vec<String>) {
        if actual < minimum {
            violations.push(format!(
                "{label} throughput ({actual:.0}/s) must be at least {minimum:.0}/s"
            ));
        }
    }

    fn latency(label: &str, actual: Duration, maximum: Duration, violations: &mut Vec<String>) {
        if actual > maximum {
            violations.push(format!("{label} ({actual:?}) must be <= {maximum:?}"));
        }
    }

    let mut violations = Vec::new();

    // 0. Environment Recording & Integrity Validation
    if results.environment.os.is_empty() {
        violations.push("OS must be recorded".to_string());
    }
    if results.environment.arch.is_empty() {
        violations.push("Arch must be recorded".to_string());
    }
    if results.environment.logical_cores < 1 {
        violations.push("Logical cores must be detected".to_string());
    }
    if results.environment.postgres_image != "postgres:16-alpine" {
        violations.push(format!(
            "postgres image must be postgres:16-alpine, got {}",
            results.environment.postgres_image
        ));
    }

    // 1. HTTP Network Concurrency Acceptance Criteria & Latency Gates
    for (c, raw, rume) in &results.concurrency_results {
        errors(
            &format!("raw axum at concurrency {c}"),
            raw.errors,
            &mut violations,
        );
        errors(
            &format!("rume pipeline at concurrency {c}"),
            rume.errors,
            &mut violations,
        );
        throughput(
            &format!("rume at concurrency {c}"),
            rume.throughput,
            100.0,
            &mut violations,
        );

        // Latency gates per concurrency tier (calibrated for the unoptimized dev/debug test profile).
        let (max_p50, max_p95, max_p99) = match *c {
            1 => (
                Duration::from_millis(5),
                Duration::from_millis(15),
                Duration::from_millis(25),
            ),
            8 => (
                Duration::from_millis(15),
                Duration::from_millis(30),
                Duration::from_millis(45),
            ),
            32 => (
                Duration::from_millis(35),
                Duration::from_millis(60),
                Duration::from_millis(80),
            ),
            _ => (
                Duration::from_millis(75),
                Duration::from_millis(120),
                Duration::from_millis(150),
            ),
        };
        latency(
            &format!("rume P50 at concurrency {c}"),
            rume.p50,
            max_p50,
            &mut violations,
        );
        latency(
            &format!("rume P95 at concurrency {c}"),
            rume.p95,
            max_p95,
            &mut violations,
        );
        latency(
            &format!("rume P99 at concurrency {c}"),
            rume.p99,
            max_p99,
            &mut violations,
        );
        latency(
            &format!("rume P50 overhead at concurrency {c}"),
            rume.p50,
            raw.p50 + Duration::from_millis(6),
            &mut violations,
        );
    }

    // 2. Physical Database Checkout Acceptance Criteria & Latency Gates
    errors(
        "sqlite checkout",
        results.sqlite_db_stats.errors,
        &mut violations,
    );
    throughput(
        "sqlite checkout",
        results.sqlite_db_stats.throughput,
        500.0,
        &mut violations,
    );
    latency(
        "sqlite P50",
        results.sqlite_db_stats.p50,
        Duration::from_millis(5),
        &mut violations,
    );
    latency(
        "sqlite P95",
        results.sqlite_db_stats.p95,
        Duration::from_millis(20),
        &mut violations,
    );
    if let Some(pg) = &results.postgres_db_stats {
        errors("postgresql checkout", pg.errors, &mut violations);
        throughput("postgresql checkout", pg.throughput, 200.0, &mut violations);
        latency(
            "postgresql P50",
            pg.p50,
            Duration::from_millis(25),
            &mut violations,
        );
        latency(
            "postgresql P95",
            pg.p95,
            Duration::from_millis(60),
            &mut violations,
        );
        latency(
            "postgresql P99",
            pg.p99,
            Duration::from_millis(200),
            &mut violations,
        );
    }

    // 3. Competing Outbox Relays Acceptance Criteria & Latency Gates
    errors(
        "competing outbox relay",
        results.outbox_stats.errors,
        &mut violations,
    );
    throughput(
        "competing outbox relay",
        results.outbox_stats.throughput,
        50.0,
        &mut violations,
    );
    latency(
        "outbox P50",
        results.outbox_stats.p50,
        Duration::from_millis(25),
        &mut violations,
    );
    latency(
        "outbox P95",
        results.outbox_stats.p95,
        Duration::from_millis(65),
        &mut violations,
    );
    latency(
        "outbox P99",
        results.outbox_stats.p99,
        Duration::from_millis(100),
        &mut violations,
    );

    // 4. Durable Job Queue Concurrent Claim & Ack Acceptance Criteria & Latency Gates
    errors("durable queue", results.job_stats.errors, &mut violations);
    throughput(
        "durable queue claim/ack",
        results.job_stats.throughput,
        30.0,
        &mut violations,
    );
    latency(
        "queue claim/ack P50",
        results.job_stats.p50,
        Duration::from_millis(30),
        &mut violations,
    );
    latency(
        "queue claim/ack P95",
        results.job_stats.p95,
        Duration::from_millis(70),
        &mut violations,
    );
    latency(
        "queue claim/ack P99",
        results.job_stats.p99,
        Duration::from_millis(150),
        &mut violations,
    );

    // 5. Full JobWorker Runtime Acceptance Criteria & Latency Gates
    errors(
        "full JobWorker runtime",
        results.worker_runtime_stats.errors,
        &mut violations,
    );
    throughput(
        "full JobWorker runtime",
        results.worker_runtime_stats.throughput,
        30.0,
        &mut violations,
    );
    latency(
        "JobWorker runtime P50",
        results.worker_runtime_stats.p50,
        Duration::from_millis(250),
        &mut violations,
    );
    latency(
        "JobWorker runtime P95",
        results.worker_runtime_stats.p95,
        Duration::from_millis(350),
        &mut violations,
    );
    latency(
        "JobWorker runtime P99",
        results.worker_runtime_stats.p99,
        Duration::from_millis(450),
        &mut violations,
    );

    violations
}

#[allow(dead_code)]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    // Why: a `harness = false` bench is enumerated by invoking it with
    // `--list`. Without this branch, nextest (which lists every target under
    // `--all-targets`) gets an unparseable banner instead of libtest-format
    // lines and aborts with "creating test list failed". Declaring the entry
    // as a benchmark also keeps `cargo nextest run` from executing it.
    if std::env::args().any(|arg| arg == "--list") {
        println!("baseline: benchmark");
        return std::process::ExitCode::SUCCESS;
    }

    let concurrencies = [1, 8, 32, 64, 128];
    let results = run_full_production_suite(&concurrencies, 2_000).await;
    if print_suite_report(&results) {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}
