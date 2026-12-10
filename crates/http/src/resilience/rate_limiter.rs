//! Sliding-window rate limiter and Tower middleware.

use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::header::HeaderName;
use axum::http::{HeaderValue, Request, Response};
use axum::response::IntoResponse;
use tower::{Layer, Service};

use crate::resilience::error::ResilienceError;
use rume_foundation::error::AppError;
use rume_foundation::time::{MonotonicInstant, monotonic_now};

/// Configuration for rate limiting policies.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Maximum allowed requests within the time window.
    pub max_requests: u32,
    /// Duration of the sliding time window.
    pub window: Duration,
    /// Maximum active key entries per memory shard before inline eviction occurs (default: 10,000).
    pub max_entries_per_shard: usize,
    /// Trusted reverse proxy IP addresses. When non-empty and socket peer matches, X-Forwarded-For is honored.
    pub trusted_proxies: Vec<std::net::IpAddr>,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_requests: 100,
            window: Duration::from_secs(60),
            max_entries_per_shard: 10_000,
            trusted_proxies: Vec::new(),
        }
    }
}

impl RateLimitConfig {
    /// Sets the maximum allowed requests within the window.
    pub fn with_max_requests(mut self, max: u32) -> Self {
        self.max_requests = max;
        self
    }

    /// Sets the sliding time window duration.
    pub fn with_window(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    /// Sets the maximum capacity of client keys tracked per memory shard.
    pub fn with_max_entries_per_shard(mut self, max: usize) -> Self {
        self.max_entries_per_shard = max.max(1);
        self
    }

    /// Adds a trusted reverse proxy IP address for client IP resolution.
    pub fn with_trusted_proxy(mut self, ip: std::net::IpAddr) -> Self {
        self.trusted_proxies.push(canonicalize_ip(ip));
        self
    }

    /// Sets the list of trusted reverse proxy IP addresses.
    pub fn with_trusted_proxies(mut self, ips: Vec<std::net::IpAddr>) -> Self {
        self.trusted_proxies = ips.into_iter().map(canonicalize_ip).collect();
        self
    }
}

/// Metadata describing rate limit status for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitStatus {
    /// Configured limit for the window.
    pub limit: u32,
    /// Remaining requests in the window.
    pub remaining: u32,
    /// Seconds until the window resets.
    pub reset_after_secs: u64,
}

const NUM_SHARDS: usize = 16;

#[derive(Debug, Default)]
struct RateLimitEntry {
    // Why: a `VecDeque` pops expired timestamps from the front in O(1)
    // instead of shifting every remaining element.
    timestamps: std::collections::VecDeque<MonotonicInstant>,
}

/// One hashed bucket of client identities plus its last full sweep.
#[derive(Debug, Default)]
struct Shard {
    clients: BTreeMap<String, RateLimitEntry>,
    /// When the whole shard was last scanned for expired entries, so a
    /// saturated shard is swept at most once per window instead of on every
    /// request (an attacker rotating identities would otherwise force a
    /// 10k-entry `retain` under the write lock per request).
    last_cleanup: Option<MonotonicInstant>,
    /// Number of full sweeps performed; exposed for tests only.
    sweeps: usize,
}

#[derive(Debug, Clone)]
enum RateLimiterBackend {
    InMemory {
        shards: Arc<[RwLock<Shard>]>,
        /// Per-instance randomized hasher state so attackers cannot precompute
        /// hash collisions targeting a single shard (`RC-21`).
        hasher_state: std::collections::hash_map::RandomState,
    },
    #[cfg(feature = "redis")]
    Redis(crate::resilience::redis::RedisRateLimiter),
}

/// In-memory or distributed Redis-backed sliding-window rate limiter.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    config: RateLimitConfig,
    backend: RateLimiterBackend,
}

impl RateLimiter {
    /// Sentinel key used for unmapped identities when an in-memory shard reaches its maximum capacity.
    pub const OVERFLOW_KEY: &'static str = "__overflow__";

    /// Creates a new in-memory rate limiter with the specified configuration.
    pub fn new(config: RateLimitConfig) -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(RwLock::new(Shard::default()));
        }
        Self {
            config,
            backend: RateLimiterBackend::InMemory {
                shards: shards.into(),
                hasher_state: std::collections::hash_map::RandomState::new(),
            },
        }
    }

    /// Creates a cluster-wide distributed rate limiter backed by Redis.
    #[cfg(feature = "redis")]
    pub fn redis(pool: rume_data::redis::RedisPool, config: RateLimitConfig) -> Self {
        Self {
            config: config.clone(),
            backend: RateLimiterBackend::Redis(crate::resilience::redis::RedisRateLimiter::new(
                pool, config,
            )),
        }
    }

    /// Returns a reference to the active rate limit configuration.
    pub fn config(&self) -> &RateLimitConfig {
        &self.config
    }

    fn shard_for<'a>(
        shards: &'a [RwLock<Shard>],
        hasher_state: &std::collections::hash_map::RandomState,
        key: &str,
    ) -> &'a RwLock<Shard> {
        use std::hash::BuildHasher;
        let idx = (hasher_state.hash_one(key) as usize) % shards.len();
        &shards[idx]
    }

    fn check_in_memory(
        config: &RateLimitConfig,
        shards: &[RwLock<Shard>],
        hasher_state: &std::collections::hash_map::RandomState,
        key: &str,
    ) -> Result<RateLimitStatus, ResilienceError> {
        let mut shard = Self::shard_for(shards, hasher_state, key).write();
        let now = monotonic_now();
        // Why: never use `now.checked_sub(config.window).unwrap_or(now)` — when
        // monotonic uptime (or paused Tokio clock) is shorter than `config.window`,
        // `checked_sub` returns `None` and falling back to `now` makes `t > now`
        // false for every timestamp, bypassing rate limiting completely.
        let in_window = |&t: &MonotonicInstant| now.saturating_duration_since(t) < config.window;

        let target_key = if shard.clients.contains_key(key) {
            // Active known identity: always enforce its recorded history.
            key
        } else {
            // 1. Prune expired entries inline if shard is at capacity to free up
            // inactive slots, but at most once per window: repeated full sweeps
            // under the write lock are the DoS this guards against.
            if shard.clients.len() >= config.max_entries_per_shard
                && shard
                    .last_cleanup
                    .is_none_or(|last| now.saturating_duration_since(last) >= config.window)
            {
                shard.clients.retain(|_, entry| {
                    entry.timestamps.retain(in_window);
                    !entry.timestamps.is_empty()
                });
                shard.last_cleanup = Some(now);
                shard.sweeps += 1;
            }

            // 2. SECURITY INVARIANT (DO NOT EVICT ACTIVE ENTRIES):
            // In naive rate-limit implementations, when a cache is full, the oldest entry is evicted
            // to make room for new keys. Under high cardinality attacks (e.g. an attacker rotating forged
            // client IPs or IDs), evicting the oldest entry wipes out that client's rate-limiting history!
            // The attacker can then immediately reuse that client identity with a fresh quota, completely
            // bypassing rate limits via cache-churn eviction.
            //
            // Fix: When the shard remains at capacity after pruning expired entries, any new unmapped identity
            // is routed to the shared `__overflow__` bucket. Furthermore, while `__overflow__` still holds
            // active timestamps in the current window, new unmapped identities continue sharing `__overflow__`
            // so a client cannot gain a fresh quota mid-window when older entries expire.
            let overflow_active = shard
                .clients
                .get(Self::OVERFLOW_KEY)
                .is_some_and(|e| e.timestamps.iter().any(in_window));
            if (shard.clients.len() >= config.max_entries_per_shard || overflow_active)
                && !shard.clients.contains_key(key)
            {
                Self::OVERFLOW_KEY
            } else {
                key
            }
        };

        let entry = shard.clients.entry(target_key.to_string()).or_default();
        // Discard timestamps older than the sliding window
        entry.timestamps.retain(in_window);

        if entry.timestamps.len() >= config.max_requests as usize {
            let oldest = entry.timestamps.front().copied().unwrap_or(now);
            let elapsed = now.saturating_duration_since(oldest);
            let retry_after = config.window.saturating_sub(elapsed).as_secs().max(1);

            return Err(ResilienceError::RateLimited {
                retry_after_secs: retry_after,
            });
        }

        entry.timestamps.push_back(now);
        let remaining = config
            .max_requests
            .saturating_sub(entry.timestamps.len() as u32);

        Ok(RateLimitStatus {
            limit: config.max_requests,
            remaining,
            reset_after_secs: config.window.as_secs(),
        })
    }

    /// Evaluates if a request from `key` is within limits, recording the request on success.
    ///
    /// Note: Redis backends are not supported by the synchronous `check` — the Redis client
    /// is async, and blocking on it from within an async context panics on a `current_thread`
    /// runtime. Use `RateLimiter::check_async` for Redis-backed limiters.
    pub fn check(&self, key: &str) -> Result<RateLimitStatus, ResilienceError> {
        match &self.backend {
            RateLimiterBackend::InMemory {
                shards,
                hasher_state,
            } => Self::check_in_memory(&self.config, shards, hasher_state, key),
            #[cfg(feature = "redis")]
            // Why: `check` is synchronous but the Redis backend is async. The previous code used
            // `tokio::task::block_in_place(|| Handle::current().block_on(r.check(key)))`, which
            // panics on a `current_thread` runtime ("block_on cannot be invoked from within a
            // runtime context"). `RateLimitService::call` already uses `check_async`, so `check`
            // no longer supports Redis backends — callers must use `check_async` instead.
            RateLimiterBackend::Redis(_) => Err(ResilienceError::Backend(
                "RateLimiter::check is unavailable for Redis backends; use RateLimiter::check_async instead"
                    .to_string(),
            )),
        }
    }

    /// Asynchronously evaluates if a request from `key` is within limits (compatible with async Redis backends).
    pub async fn check_async(&self, key: &str) -> Result<RateLimitStatus, ResilienceError> {
        match &self.backend {
            RateLimiterBackend::InMemory {
                shards,
                hasher_state,
            } => Self::check_in_memory(&self.config, shards, hasher_state, key),
            #[cfg(feature = "redis")]
            RateLimiterBackend::Redis(r) => r.check(key).await,
        }
    }

    /// Prunes expired client entries whose recorded requests fall outside the sliding window.
    pub fn prune_expired(&self) {
        match &self.backend {
            RateLimiterBackend::InMemory { shards, .. } => {
                let now = monotonic_now();
                let window = self.config.window;
                for shard in shards.iter() {
                    let mut shard = shard.write();
                    shard.clients.retain(|_, entry| {
                        entry
                            .timestamps
                            .retain(|&t| now.saturating_duration_since(t) < window);
                        !entry.timestamps.is_empty()
                    });
                    shard.last_cleanup = Some(now);
                }
            }
            #[cfg(feature = "redis")]
            RateLimiterBackend::Redis(_) => {}
        }
    }

    /// Spawns a background task that periodically prunes expired client entries at the given interval.
    ///
    /// The returned [`EvictionTask`] supervises the loop: dropping it (or calling
    /// [`EvictionTask::shutdown`]) stops the task, so it cannot outlive its owner.
    pub fn spawn_background_eviction(&self, interval: Duration) -> EvictionTask {
        // Why: `tokio::time::interval` panics on a zero period, and a zero
        // interval would spin a core; reject it with a clear message.
        assert!(
            !interval.is_zero(),
            "background eviction interval must be greater than zero"
        );
        let limiter = self.clone();
        let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            let mut timer = tokio::time::interval(interval);
            loop {
                tokio::select! {
                    _ = timer.tick() => limiter.prune_expired(),
                    _ = shutdown_rx.changed() => break,
                }
            }
        });
        EvictionTask {
            shutdown,
            handle: Some(handle),
        }
    }
}

/// Supervised handle for [`RateLimiter::spawn_background_eviction`].
///
/// Dropping the handle signals the loop to stop and aborts it; use
/// [`shutdown`](Self::shutdown) to await a clean exit.
#[derive(Debug)]
pub struct EvictionTask {
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl EvictionTask {
    /// Signals the loop to stop and waits for it to finish.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for EvictionTask {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Tower middleware layer enforcing rate limits.
#[derive(Clone)]
pub struct RateLimitLayer {
    limiter: RateLimiter,
}

impl RateLimitLayer {
    /// Creates a new rate limit layer.
    pub fn new(limiter: RateLimiter) -> Self {
        Self { limiter }
    }
}

impl<S> Layer<S> for RateLimitLayer {
    type Service = RateLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RateLimitService {
            inner,
            limiter: self.limiter.clone(),
        }
    }
}

/// Tower service for rate limiting.
#[derive(Clone)]
pub struct RateLimitService<S> {
    inner: S,
    limiter: RateLimiter,
}

impl<S> Service<Request<Body>> for RateLimitService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let limiter = self.limiter.clone();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        // Extract client key:
        // 1. Resolved tenant context from request extensions (if present)
        #[cfg(feature = "tenancy")]
        let resolved_tenant_id = req
            .extensions()
            .get::<rume_security::tenant::Tenant>()
            .map(|t| t.id.as_str())
            .or_else(|| {
                req.extensions()
                    .get::<rume_security::tenant::TenantContext>()
                    .map(|tc| tc.id.as_str())
            });
        #[cfg(not(feature = "tenancy"))]
        let resolved_tenant_id: Option<&str> = None;

        // 2. Client identity from socket peer (ConnectInfo) or trusted proxy
        let socket_ip = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|ci| ci.0.ip());

        // Why: per RFC 9110 §5.3, multiple `X-Forwarded-For` header lines are
        // semantically equivalent to joining them in order with `, `. Reading
        // only `.get("x-forwarded-for")` ignores subsequent header lines appended
        // by a reverse proxy and lets an attacker spoof the first header line.
        // Fail closed to `peer` if any header line is empty or non-UTF-8 (`RC-16`).
        let ip_key = match fold_forwarded_headers(req.headers()) {
            Ok(folded_xff) => resolve_forwarded_client_ip(
                socket_ip,
                folded_xff.as_deref(),
                &limiter.config().trusted_proxies,
            ),
            Err(()) => {
                resolve_forwarded_client_ip(socket_ip, None, &limiter.config().trusted_proxies)
            }
        };

        // Why: `TenantLayer` resolves `Tenant` from untrusted request input (e.g. `X-Tenant-ID`)
        // before authentication or `RateLimitLayer` runs. Keying by `tenant:<id>` without
        // verifying that an authenticated `AuthUser` is bound to that tenant would let an
        // unauthenticated caller exhaust a victim tenant's shared bucket (DoS) or rotate
        // `X-Tenant-ID` across tenants to gain a fresh allowance per tenant and bypass their IP
        // rate limit. Therefore, only use the shared `tenant_auth:<len>:<id>` bucket when an
        // authenticated `AuthUser` matches the resolved tenant; all unauthenticated requests (even
        // when a resolved `Tenant` extension is present) share one per-client IP bucket
        // (`ip_anon:<ip_key>`) that does not reset when the resolved tenant changes.
        #[cfg(feature = "tenancy")]
        let authenticated_for_tenant = resolved_tenant_id.is_some_and(|tid| {
            req.extensions()
                .get::<rume_security::auth::identity::AuthUser>()
                .and_then(|u| {
                    u.tenant_id
                        .as_deref()
                        .or_else(|| u.metadata.get("tenant_id").map(String::as_str))
                        .or_else(|| u.metadata.get("organization_id").map(String::as_str))
                })
                == Some(tid)
        });
        // Why: without the tenancy feature there is no authenticated tenant
        // identity to verify against, so every request stays in the per-IP bucket.
        #[cfg(not(feature = "tenancy"))]
        let authenticated_for_tenant = false;

        let client_key = match (resolved_tenant_id, authenticated_for_tenant) {
            (Some(tid), true) => format!("tenant_auth:{}:{tid}", tid.len()),
            _ => format!("ip_anon:{ip_key}"),
        };

        Box::pin(async move {
            match limiter.check_async(&client_key).await {
                Ok(status) => {
                    let mut response = inner.call(req).await?;
                    let headers = response.headers_mut();
                    if let Ok(limit_val) = HeaderValue::from_str(&status.limit.to_string()) {
                        headers.insert(HeaderName::from_static("x-ratelimit-limit"), limit_val);
                    }
                    if let Ok(rem_val) = HeaderValue::from_str(&status.remaining.to_string()) {
                        headers.insert(HeaderName::from_static("x-ratelimit-remaining"), rem_val);
                    }
                    Ok(response)
                }
                Err(err) => {
                    // Why: `Retry-After` only describes a real throttle. A
                    // backend failure is a 500 and must not tell clients to
                    // retry after a fixed delay.
                    let retry_secs = match &err {
                        ResilienceError::RateLimited { retry_after_secs } => {
                            Some(*retry_after_secs)
                        }
                        _ => None,
                    };

                    let app_err: AppError = err.into();
                    let mut response = app_err.into_response();
                    if let (Some(retry_secs), true) =
                        (retry_secs, response.status().is_client_error())
                    {
                        let headers = response.headers_mut();
                        if let Ok(val) = HeaderValue::from_str(&retry_secs.to_string()) {
                            headers.insert(axum::http::header::RETRY_AFTER, val);
                        }
                        // Why: throttled clients need the same budget headers as
                        // allowed ones, with zero remaining and the reset time.
                        let limit = limiter.config().max_requests.to_string();
                        if let Ok(val) = HeaderValue::from_str(&limit) {
                            headers.insert(HeaderName::from_static("x-ratelimit-limit"), val);
                        }
                        headers.insert(
                            HeaderName::from_static("x-ratelimit-remaining"),
                            HeaderValue::from_static("0"),
                        );
                        if let Ok(val) = HeaderValue::from_str(&retry_secs.to_string()) {
                            headers.insert(HeaderName::from_static("x-ratelimit-reset"), val);
                        }
                    }
                    Ok(response)
                }
            }
        })
    }
}

/// Resolves the genuine client IP address from the direct socket peer and optional `X-Forwarded-For` chain.
///
/// # Security and Proxy Invariants (CRITICAL — DO NOT USE `s.split(',').next()`)
///
/// ## The Spoofing Vulnerability in Naive Parsers:
/// An HTTP client connects to an edge proxy (e.g., Cloudflare, ALB, Nginx). If the client sends an initial header
/// `X-Forwarded-For: 1.1.1.1`, the proxy appends the client's actual IP (`203.0.113.195`), producing:
/// `X-Forwarded-For: 1.1.1.1, 203.0.113.195`.
///
/// A naive parser that takes the first IP (`s.split(',').next()`) trusts the attacker-controlled `1.1.1.1`.
/// The attacker can rotate this header on every request to obtain a fresh rate limit bucket, completely bypassing
/// IP-based rate limiting, geofencing, and security auditing!
///
/// ## Secure Right-to-Left (RTL) Proxy Chain Evaluation:
/// Intermediate reverse proxies append IPs to the **right** of `X-Forwarded-For`.
/// 1. If the direct socket peer (`socket_ip`) is missing or not in `trusted_proxies`, `X-Forwarded-For` is completely ignored.
///    The untrusted socket peer is used directly as the client identity.
/// 2. If the direct socket peer is in `trusted_proxies`, `X-Forwarded-For` is parsed from right to left (`rsplit(',')`).
/// 3. Any IP belonging to `trusted_proxies` is an internal proxy hop and is safely skipped.
/// 4. The **first untrusted IP** encountered from the right is the genuine client IP that connected to our trusted proxy edge.
/// 5. If all IPs in the chain belong to trusted proxies, the leftmost valid IP is used as the originator.
fn canonicalize_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map(std::net::IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// Resolves the client IP from the socket address and a forwarded header,
/// trusting `Forwarded`/`X-Forwarded-For` only from `trusted_proxies`.
pub fn resolve_forwarded_client_ip(
    socket_ip: Option<std::net::IpAddr>,
    forwarded_header: Option<&str>,
    trusted_proxies: &[std::net::IpAddr],
) -> String {
    let Some(raw_peer) = socket_ip else {
        return "client_default".to_string();
    };
    // Why: dual-stack sockets represent IPv4 peers as IPv4-mapped IPv6 (`::ffff:a.b.c.d`).
    // Canonicalizing to IPv4 ensures trusted-proxy matching and rate-limit buckets are
    // identical across IPv4 and dual-stack IPv6 representations (`RC-07`).
    let peer = canonicalize_ip(raw_peer);
    let is_trusted = |candidate: std::net::IpAddr| {
        trusted_proxies
            .iter()
            .any(|&proxy| canonicalize_ip(proxy) == candidate)
    };

    if trusted_proxies.is_empty() || !is_trusted(peer) {
        return format!("ip:{peer}");
    }

    if let Some(chain) = forwarded_header {
        let mut last_valid_ip = None;
        for hop in chain.rsplit(',') {
            let trimmed = hop.trim();
            // Why: fail closed to `peer` on any empty or unparseable hop instead of skipping
            // it and walking left into attacker-controlled `X-Forwarded-For` entries (`RC-21`).
            if trimmed.is_empty() {
                return format!("ip:{peer}");
            }
            let Ok(raw_ip) = trimmed.parse::<std::net::IpAddr>() else {
                return format!("ip:{peer}");
            };
            let ip = canonicalize_ip(raw_ip);
            if !is_trusted(ip) {
                return format!("ip:{ip}");
            }
            last_valid_ip = Some(ip);
        }
        if let Some(leftmost) = last_valid_ip {
            return format!("ip:{leftmost}");
        }
    }

    format!("ip:{peer}")
}

fn fold_forwarded_headers(headers: &axum::http::HeaderMap) -> Result<Option<String>, ()> {
    let mut parts = Vec::new();
    for val in headers.get_all("x-forwarded-for") {
        // Why: fail closed on any non-UTF-8 or empty/whitespace-only `X-Forwarded-For`
        // line rather than skipping it and exposing an earlier attacker-controlled line.
        let Ok(s) = val.to_str() else {
            return Err(());
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(());
        }
        parts.push(trimmed);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join(", ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_foundation::time::TestClock;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_enforces_limit_when_uptime_is_less_than_window() {
        let window = Duration::MAX;
        assert!(
            std::time::Instant::now().checked_sub(window).is_none(),
            "precondition: Instant::now() - window must underflow to exercise the regression"
        );
        let limiter = RateLimiter::new(RateLimitConfig {
            max_requests: 2,
            window,
            ..RateLimitConfig::default()
        });
        assert!(limiter.check("client-1").is_ok());
        assert!(limiter.check("client-1").is_ok());
        let err = limiter.check("client-1").unwrap_err();
        assert!(matches!(err, ResilienceError::RateLimited { .. }));

        // prune_expired must also retain timestamps when uptime < window.
        limiter.prune_expired();
        assert!(matches!(
            limiter.check("client-1"),
            Err(ResilienceError::RateLimited { .. })
        ));
    }

    #[test]
    fn fold_forwarded_headers_uses_rightmost_header_line() {
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.99"));
        let folded = fold_forwarded_headers(&headers).expect("valid xff headers");
        let proxy = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip = resolve_forwarded_client_ip(Some(proxy), folded.as_deref(), &[proxy]);
        assert_eq!(ip, "ip:203.0.113.99");
    }

    #[test]
    fn fold_forwarded_headers_fails_closed_on_empty_or_non_utf8_header_line() {
        let proxy = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        // Empty trailing X-Forwarded-For line must fail closed to `peer`, not fall back to `1.2.3.4`.
        let mut headers = axum::http::HeaderMap::new();
        headers.append("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        headers.append("x-forwarded-for", HeaderValue::from_static(""));
        assert!(fold_forwarded_headers(&headers).is_err());
        let ip = match fold_forwarded_headers(&headers) {
            Ok(folded) => resolve_forwarded_client_ip(Some(proxy), folded.as_deref(), &[proxy]),
            Err(()) => resolve_forwarded_client_ip(Some(proxy), None, &[proxy]),
        };
        assert_eq!(ip, "ip:10.0.0.1");

        // Whitespace-only line must also fail closed.
        let mut ws_headers = axum::http::HeaderMap::new();
        ws_headers.append("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        ws_headers.append("x-forwarded-for", HeaderValue::from_static("   "));
        assert!(fold_forwarded_headers(&ws_headers).is_err());

        // Non-UTF-8 header value must also fail closed.
        let mut non_utf8 = axum::http::HeaderMap::new();
        non_utf8.append("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        non_utf8.append(
            "x-forwarded-for",
            HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
        );
        assert!(fold_forwarded_headers(&non_utf8).is_err());
    }

    #[test]
    fn resolve_forwarded_client_ip_fails_closed_on_unparseable_hop() {
        let proxy = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        // An attacker prepends `1.2.3.4` and an unparseable hop sits to the right.
        // Failing closed must return `peer` rather than walking left into `1.2.3.4`.
        let ip = resolve_forwarded_client_ip(
            Some(proxy),
            Some("1.2.3.4, not-an-ip, 10.0.0.1"),
            &[proxy],
        );
        assert_eq!(ip, "ip:10.0.0.1");

        // Empty hop also fails closed to `peer`.
        let ip_empty =
            resolve_forwarded_client_ip(Some(proxy), Some("1.2.3.4, , 10.0.0.1"), &[proxy]);
        assert_eq!(ip_empty, "ip:10.0.0.1");
    }

    #[test]
    fn ipv4_mapped_ipv6_matches_trusted_proxy_and_shares_rate_limit_bucket() {
        let proxy_v4 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let proxy_v6_mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        let client_v4: IpAddr = "203.0.113.5".parse().unwrap();
        let client_v6_mapped: IpAddr = "::ffff:203.0.113.5".parse().unwrap();

        // Dual-stack peer `::ffff:10.0.0.1` matches IPv4 trusted proxy `10.0.0.1`
        let resolved_via_mapped_proxy = resolve_forwarded_client_ip(
            Some(proxy_v6_mapped),
            Some("1.1.1.1, ::ffff:203.0.113.5, ::ffff:10.0.0.1"),
            &[proxy_v4],
        );
        assert_eq!(resolved_via_mapped_proxy, "ip:203.0.113.5");

        // Direct peer `::ffff:203.0.113.5` produces the exact same bucket key as `203.0.113.5`
        let key_v4 = resolve_forwarded_client_ip(Some(client_v4), None, &[]);
        let key_v6_mapped = resolve_forwarded_client_ip(Some(client_v6_mapped), None, &[]);
        assert_eq!(key_v4, "ip:203.0.113.5");
        assert_eq!(key_v6_mapped, key_v4);

        // Builder canonicalizes trusted proxies too
        let cfg = RateLimitConfig::default().with_trusted_proxy(proxy_v6_mapped);
        assert_eq!(cfg.trusted_proxies, vec![proxy_v4]);
    }

    #[test]
    fn saturated_shard_sweeps_at_most_once_per_window() {
        use std::hash::BuildHasher;

        let config = RateLimitConfig {
            max_requests: 10,
            window: Duration::from_secs(60),
            max_entries_per_shard: 8,
            ..RateLimitConfig::default()
        };
        let limiter = RateLimiter::new(config.clone());
        // With no backend features enabled `InMemory` is the only variant, so the
        // let-else pattern is irrefutable; keep the arm for feature builds.
        #[allow(irrefutable_let_patterns)]
        let RateLimiterBackend::InMemory {
            shards,
            hasher_state,
        } = &limiter.backend
        else {
            unreachable!("in-memory limiter");
        };

        // Collect keys that all land in the first shard.
        let mut keys = Vec::new();
        let mut candidate = 0u64;
        while keys.len() < 1_000 {
            let (octet, last) = (candidate / 256, candidate % 256);
            let key = format!("ip:10.0.{octet}.{last}");
            if (hasher_state.hash_one(&key) as usize).is_multiple_of(shards.len()) {
                keys.push(key);
            }
            candidate += 1;
        }

        // Fill the shard to capacity, then hammer it with unique identities.
        for key in keys.iter().take(config.max_entries_per_shard) {
            limiter.check(key).expect("under capacity");
        }
        for key in keys.iter().skip(config.max_entries_per_shard) {
            let _ = limiter.check(key);
        }

        let sweeps = shards[0].read().sweeps;
        assert_eq!(
            sweeps, 1,
            "a saturated shard must be swept at most once per window, got {sweeps}"
        );
    }

    #[tokio::test]
    async fn sliding_window_is_driven_by_the_scoped_clock() {
        let clock = Arc::new(TestClock::frozen_at(rume_foundation::time::now()));
        rume_foundation::time::scope(clock.clone(), async move {
            let limiter = RateLimiter::new(RateLimitConfig {
                max_requests: 1,
                window: Duration::from_secs(10),
                ..RateLimitConfig::default()
            });

            assert!(limiter.check("client").is_ok());
            assert!(matches!(
                limiter.check("client"),
                Err(ResilienceError::RateLimited { .. })
            ));

            clock.advance(Duration::from_secs(11));
            assert!(
                limiter.check("client").is_ok(),
                "advancing the scoped clock must expire the sliding window"
            );
        })
        .await;
    }
}
