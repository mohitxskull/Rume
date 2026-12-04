use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::config::HttpCacheConfig;
use super::directives::apply_cache_headers;

/// Serialized cache entry for a full response.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedHttpResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, Vec<u8>)>,
    pub(super) body: Vec<u8>,
    pub(super) etag: String,
}

/// RFC 9110 §15.4.5 headers that must be preserved on `304 Not Modified` responses.
pub(super) const NOT_MODIFIED_PRESERVED_HEADERS: [HeaderName; 6] = [
    header::ETAG,
    header::CACHE_CONTROL,
    header::VARY,
    header::EXPIRES,
    header::CONTENT_LOCATION,
    header::DATE,
];

pub(super) fn not_modified_response_from_headers(
    etag: &str,
    source_headers: &axum::http::HeaderMap,
    config: &HttpCacheConfig,
    is_authenticated: bool,
) -> Response {
    let mut res = StatusCode::NOT_MODIFIED.into_response();
    for name in &NOT_MODIFIED_PRESERVED_HEADERS {
        for val in source_headers.get_all(name) {
            res.headers_mut().append(name.clone(), val.clone());
        }
    }
    if let Ok(val) = HeaderValue::from_str(etag) {
        res.headers_mut().insert(header::ETAG, val);
    }
    apply_cache_headers(res.headers_mut(), config, is_authenticated);
    res
}

pub(super) fn not_modified_response_from_cached(
    cached: &CachedHttpResponse,
    config: &HttpCacheConfig,
    is_authenticated: bool,
) -> Response {
    let mut source_headers = axum::http::HeaderMap::new();
    for (k, v) in &cached.headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_bytes(v),
        ) {
            source_headers.append(name, val);
        }
    }
    not_modified_response_from_headers(&cached.etag, &source_headers, config, is_authenticated)
}

pub(super) fn response_from_cached(
    cached: CachedHttpResponse,
    head_only: bool,
    config: &HttpCacheConfig,
    is_authenticated: bool,
) -> Response {
    let status = StatusCode::from_u16(cached.status).unwrap_or(StatusCode::OK);
    let body = if head_only {
        Body::empty()
    } else {
        Body::from(cached.body)
    };
    let mut res = Response::new(body);
    *res.status_mut() = status;
    for (k, v) in cached.headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_bytes(&v),
        ) {
            res.headers_mut().append(name, val);
        }
    }
    if let Ok(val) = HeaderValue::from_str(&cached.etag) {
        res.headers_mut().insert(header::ETAG, val);
    }
    apply_cache_headers(res.headers_mut(), config, is_authenticated);
    res
}
