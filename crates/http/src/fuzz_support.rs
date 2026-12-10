//! Internal parser entry points exposed to the `fuzz/` targets.
//!
//! This module exists only behind the `fuzzing` feature so the fuzz crate can
//! exercise parsers that are deliberately private to their modules in normal
//! builds. Nothing here is part of the public API contract.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderName};

fn headers_from(lines: &str) -> HeaderMap {
    let mut map = HeaderMap::new();
    for line in lines.lines().take(16) {
        if let Some((name, value)) = line.split_once(':')
            && let (Ok(name), Ok(value)) = (
                HeaderName::try_from(name.trim()),
                axum::http::HeaderValue::try_from(value.trim()),
            )
        {
            map.append(name, value);
        }
    }
    map
}

/// Exercises the request `Cache-Control` parser, returning `(skip_read, skip_write)`.
pub fn fuzz_parse_request_cache_control(value: Option<&str>) -> (bool, bool) {
    let mut map = HeaderMap::new();
    if let Some(value) = value
        && let Ok(value) = axum::http::HeaderValue::try_from(value)
    {
        map.insert(axum::http::header::CACHE_CONTROL, value);
    }
    let directives = crate::http_cache::directives::parse_request_cache_control(&map);
    (directives.skip_read, directives.skip_write)
}

/// Exercises response cacheability and TTL derivation.
pub fn fuzz_cache_response_policy(headers: &str) {
    let map = headers_from(headers);
    let vary: Vec<HeaderName> = map.keys().cloned().collect();
    let _ = crate::http_cache::directives::response_cache_ttl(&map, Duration::from_secs(60));
    let _ = crate::http_cache::directives::is_cacheable_response(&map, &vary);
}

/// Exercises ETag computation and weak/strong conditional matching.
pub fn fuzz_etag_matching(body: &[u8], header_val: &str, weak: bool) {
    let current = crate::http_cache::etag::compute_etag(body, weak);
    let _ = crate::http_cache::etag::etag_matches_weak(header_val, &current);
    let _ = crate::http_cache::etag::etag_matches_strong(header_val, &current);
}

/// Exercises trusted-proxy `Forwarded`/`X-Forwarded-For` resolution.
pub fn fuzz_resolve_forwarded(
    socket_ip: Option<std::net::IpAddr>,
    header: Option<&str>,
    trusted: &[std::net::IpAddr],
) -> String {
    crate::resilience::rate_limiter::resolve_forwarded_client_ip(socket_ip, header, trusted)
}

/// Exercises the inbound webhook `t=<timestamp>,v1=<hex>` signature parser.
pub fn fuzz_parse_webhook_signature(header_val: &str) -> bool {
    crate::webhooks::parse_signature_header(header_val).is_some()
}
