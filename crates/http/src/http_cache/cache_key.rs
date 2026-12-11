use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderName, Request, header};
use rume_data::cache::CacheBackend;
use sha2::{Digest, Sha256};

use super::config::HttpCacheConfig;

fn push_framed(buf: &mut String, value: &str) {
    use std::fmt::Write as _;
    let _ = write!(buf, "{}:{value}|", value.len());
}

fn hash_header_values(headers: &axum::http::HeaderMap, name: &HeaderName) -> Option<String> {
    let mut iter = headers.get_all(name).iter().peekable();
    iter.peek()?;
    let mut hasher = Sha256::new();
    for val in iter {
        let bytes = val.as_bytes();
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    Some(hex::encode(hasher.finalize()))
}

fn extract_tenant_id(req: &Request<Body>) -> Option<&str> {
    req.extensions()
        .get::<rume_foundation::identity::RequestIdentity>()
        .and_then(|identity| identity.tenant())
        .map(rume_foundation::identity::TenantId::as_str)
}

pub(super) fn derive_generation_key(req: &Request<Body>, authority: Option<&str>) -> String {
    let mut key = String::from("rume:http_cache_gen:");
    match authority {
        Some(auth) => {
            key.push_str("h1:");
            push_framed(&mut key, auth);
        }
        None => key.push_str("h0:|"),
    }
    match extract_tenant_id(req) {
        Some(tid) => {
            key.push_str("1:");
            push_framed(&mut key, tid);
        }
        None => key.push_str("0:|"),
    }
    push_framed(&mut key, req.uri().path());
    key
}

pub(super) async fn load_generation(backend: &dyn CacheBackend, gen_key: &str) -> u128 {
    backend
        .get(gen_key)
        .await
        .ok()
        .flatten()
        .and_then(|bytes| <[u8; 16]>::try_from(bytes.as_slice()).ok())
        .map(u128::from_be_bytes)
        .unwrap_or(0)
}

pub(super) async fn bump_generation(backend: &dyn CacheBackend, gen_key: &str, ttl: Duration) {
    // Why: write a random 128-bit UUID v4 generation token directly without reading
    // any prior counter. A sequential `u64` RMW counter resets to `1` whenever `gen_key`
    // expires or is evicted, which can collide with a still-live entry cached under
    // generation `1` and resurrect stale data (`RC-03`).
    let token = rume_foundation::id::uuid_v4().as_u128();
    let _ = backend
        .set(
            gen_key,
            token.to_be_bytes().to_vec(),
            Some(ttl.saturating_mul(2)),
        )
        .await;
}

pub(super) fn derive_cache_key(
    req: &Request<Body>,
    authority: Option<&str>,
    config: &HttpCacheConfig,
    scope: &super::layer::CacheScope,
    generation: u128,
) -> String {
    let pq = req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or_else(|| req.uri().path());
    let tenant_id = match scope {
        super::layer::CacheScope::Anonymous => None,
        super::layer::CacheScope::Tenant(_) => extract_tenant_id(req),
    };

    let mut key = String::from("rume:http_cache:");
    match scope {
        super::layer::CacheScope::Anonymous => key.push_str("anon:"),
        super::layer::CacheScope::Tenant(policy) => {
            key.push_str("tenant:");
            push_framed(&mut key, policy.namespace());
        }
    }
    key.push_str(&generation.to_string());
    key.push(':');
    match authority {
        Some(auth) => {
            key.push_str("h1:");
            push_framed(&mut key, auth);
        }
        None => key.push_str("h0:|"),
    }
    match tenant_id {
        Some(tid) => {
            key.push_str("1:");
            push_framed(&mut key, tid);
        }
        None => key.push_str("0:|"),
    }
    push_framed(&mut key, pq);
    for name in &config.vary_headers {
        push_framed(&mut key, name.as_str());
        match hash_header_values(req.headers(), name) {
            Some(digest) => {
                key.push_str("1:");
                push_framed(&mut key, &digest);
            }
            None => key.push_str("0:|"),
        }
    }
    if config.cache_authenticated {
        match hash_header_values(req.headers(), &header::AUTHORIZATION) {
            Some(digest) => {
                key.push_str("a1:");
                push_framed(&mut key, &digest);
            }
            None => key.push_str("a0:|"),
        }
        match hash_header_values(req.headers(), &header::COOKIE) {
            Some(digest) => {
                key.push_str("c1:");
                push_framed(&mut key, &digest);
            }
            None => key.push_str("c0:|"),
        }
    }
    key
}
