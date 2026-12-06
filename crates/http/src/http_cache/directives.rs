use std::time::Duration;

use axum::http::{HeaderName, HeaderValue, header};

use super::config::HttpCacheConfig;
use super::headers::joined_header_values;

/// Read/write behavior requested by a request's `Cache-Control` directives.
pub(crate) struct RequestCacheDirectives {
    pub(crate) skip_read: bool,
    pub(crate) skip_write: bool,
}

fn parse_directive_delta_seconds(raw_value: Option<&str>) -> Option<u64> {
    let v = raw_value?.trim().trim_matches('"');
    v.parse::<u64>().ok()
}

pub(crate) fn parse_request_cache_control(
    headers: &axum::http::HeaderMap,
) -> RequestCacheDirectives {
    let mut directives = RequestCacheDirectives {
        skip_read: false,
        skip_write: false,
    };
    for val in headers.get_all(header::CACHE_CONTROL) {
        let Ok(s) = val.to_str() else {
            return RequestCacheDirectives {
                skip_read: true,
                skip_write: true,
            };
        };
        for directive in s.split(',') {
            let mut parts = directive.splitn(2, '=');
            let name = parts.next().unwrap_or("").trim();
            let value = parts.next();
            if name.eq_ignore_ascii_case("no-store") {
                directives.skip_read = true;
                directives.skip_write = true;
            } else if name.eq_ignore_ascii_case("no-cache")
                || (name.eq_ignore_ascii_case("max-age")
                    && parse_directive_delta_seconds(value).is_none_or(|secs| secs == 0))
            {
                directives.skip_read = true;
            }
        }
    }
    directives
}

pub(crate) fn response_cache_ttl(
    headers: &axum::http::HeaderMap,
    config_ttl: Duration,
) -> Duration {
    let mut s_maxage: Option<u64> = None;
    let mut max_age: Option<u64> = None;
    for val in headers.get_all(header::CACHE_CONTROL) {
        if let Ok(s) = val.to_str() {
            for directive in s.split(',') {
                let mut parts = directive.splitn(2, '=');
                let name = parts.next().unwrap_or("").trim();
                let value = parts.next();
                if name.eq_ignore_ascii_case("s-maxage")
                    && let Some(secs) = parse_directive_delta_seconds(value)
                {
                    s_maxage = Some(s_maxage.map_or(secs, |cur| cur.min(secs)));
                } else if name.eq_ignore_ascii_case("max-age")
                    && let Some(secs) = parse_directive_delta_seconds(value)
                {
                    max_age = Some(max_age.map_or(secs, |cur| cur.min(secs)));
                }
            }
        }
    }
    match s_maxage.or(max_age) {
        Some(secs) => config_ttl.min(Duration::from_secs(secs)),
        None => config_ttl,
    }
}

pub(crate) fn is_cacheable_response(
    headers: &axum::http::HeaderMap,
    vary_headers: &[HeaderName],
) -> bool {
    if headers.contains_key(header::SET_COOKIE) {
        return false;
    }
    for val in headers.get_all(header::VARY) {
        let Ok(s) = val.to_str() else {
            return false;
        };
        for token in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            if token == "*"
                || !vary_headers
                    .iter()
                    .any(|configured| configured.as_str().eq_ignore_ascii_case(token))
            {
                return false;
            }
        }
    }
    for val in headers.get_all(header::CACHE_CONTROL) {
        // Why: fail closed on non-UTF-8 `Cache-Control` headers, matching `VARY` (`RC-03`).
        let Ok(s) = val.to_str() else {
            return false;
        };
        for directive in s.split(',') {
            let mut parts = directive.splitn(2, '=');
            let name = parts.next().unwrap_or("").trim();
            let value = parts.next();
            if name.eq_ignore_ascii_case("private")
                || name.eq_ignore_ascii_case("no-store")
                || name.eq_ignore_ascii_case("no-cache")
            {
                return false;
            }
            if (name.eq_ignore_ascii_case("max-age") || name.eq_ignore_ascii_case("s-maxage"))
                && parse_directive_delta_seconds(value).is_none_or(|secs| secs == 0)
            {
                return false;
            }
        }
    }
    true
}

fn rewrite_cache_control_private(cc: &str) -> String {
    let mut directives: Vec<&str> = Vec::new();
    let mut has_private = false;
    for raw in cc.split(',') {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = trimmed.split('=').next().unwrap_or("").trim();
        if name.eq_ignore_ascii_case("public") {
            if !has_private {
                directives.push("private");
                has_private = true;
            }
        } else {
            if name.eq_ignore_ascii_case("private") {
                has_private = true;
            }
            directives.push(trimmed);
        }
    }
    if !has_private {
        directives.insert(0, "private");
    }
    directives.join(", ")
}

pub(super) fn apply_cache_headers(
    headers: &mut axum::http::HeaderMap,
    config: &HttpCacheConfig,
    is_authenticated: bool,
) {
    if is_authenticated {
        if let Some(existing) = joined_header_values(headers, &header::CACHE_CONTROL)
            .map(|s| rewrite_cache_control_private(&s))
            .and_then(|s| HeaderValue::from_str(&s).ok())
        {
            headers.insert(header::CACHE_CONTROL, existing);
        } else if let Some(ref cc) = config.cache_control
            && let Ok(val) = HeaderValue::from_str(&rewrite_cache_control_private(cc))
        {
            headers.insert(header::CACHE_CONTROL, val);
        } else {
            // Why: when `cache_authenticated == true` and `without_cache_control()` is
            // configured, still emit `Cache-Control: private` so downstream CDNs never
            // treat an authenticated response as publicly cacheable (`RC-37`).
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
        }
    } else if let Some(ref cc) = config.cache_control
        && !headers.contains_key(header::CACHE_CONTROL)
        && let Ok(val) = HeaderValue::from_str(cc)
    {
        headers.insert(header::CACHE_CONTROL, val);
    }
    if !config.vary_headers.is_empty() && !headers.contains_key(header::VARY) {
        let vary_val = config
            .vary_headers
            .iter()
            .map(HeaderName::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if let Ok(val) = HeaderValue::from_str(&vary_val) {
            headers.insert(header::VARY, val);
        }
    }
}
