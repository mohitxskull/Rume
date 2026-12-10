use axum::body::Body;
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::config::HttpCacheConfig;
use super::directives::apply_cache_headers;

/// Version byte of the binary cache envelope.
const ENVELOPE_VERSION: u8 = 1;

/// Serialized cache entry for a full response.
///
/// The metadata is JSON; the body is stored raw, so a 10 KiB body costs 10 KiB
/// instead of the ~4x expansion of a JSON byte array.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedHttpResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, Vec<u8>)>,
    #[serde(skip)]
    pub(super) body: Vec<u8>,
    pub(super) etag: String,
}

impl CachedHttpResponse {
    /// Encodes `[version][meta_len: u32 BE][json meta][raw body]`.
    pub(super) fn encode(&self) -> Option<Vec<u8>> {
        let meta = serde_json::to_vec(self).ok()?;
        let meta_len = u32::try_from(meta.len()).ok()?;
        let mut out = Vec::with_capacity(5 + meta.len() + self.body.len());
        out.push(ENVELOPE_VERSION);
        out.extend_from_slice(&meta_len.to_be_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&self.body);
        Some(out)
    }

    /// Decodes an envelope; corrupt or unknown-version bytes are a cache miss.
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let (&version, rest) = bytes.split_first()?;
        if version != ENVELOPE_VERSION {
            tracing::debug!(
                version,
                "ignoring cache entry with an unknown envelope version"
            );
            return None;
        }
        let (len_bytes, rest) = rest.split_at_checked(4)?;
        let meta_len = usize::try_from(u32::from_be_bytes(len_bytes.try_into().ok()?)).ok()?;
        let (meta, body) = rest.split_at_checked(meta_len)?;
        let mut cached: Self = match serde_json::from_slice(meta) {
            Ok(cached) => cached,
            Err(err) => {
                tracing::debug!(error = %err, "ignoring corrupt cache entry metadata");
                return None;
            }
        };
        cached.body = body.to_vec();
        Some(cached)
    }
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
