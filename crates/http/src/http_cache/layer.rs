use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rume_data::cache::CacheBackend;
use rume_foundation::identity::RequestIdentity;
use tower::{Layer, Service};

use super::body::{BufferedBody, MAX_CACHEABLE_BODY_BYTES, buffer_or_passthrough_body};
use super::cache_key::{bump_generation, derive_cache_key, derive_generation_key, load_generation};
use super::config::HttpCacheConfig;
use super::directives::{
    apply_cache_headers, is_cacheable_response, parse_request_cache_control, response_cache_ttl,
};
use super::etag::{compute_etag, etag_matches_strong, etag_matches_weak};
use super::headers::{
    RequestAuthority, StrictHeaderValues, extract_header_values_strict, extract_request_authority,
    joined_header_values,
};
use super::response::{
    CachedHttpResponse, not_modified_response_from_cached, not_modified_response_from_headers,
    response_from_cached,
};

use super::policy::TenantKeyPolicy;

/// Whether cached responses are scoped to the request tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheScope {
    /// Tenant identity is ignored; use only when responses cannot vary by tenant.
    Anonymous,
    /// Tenant identity is part of every key under the policy's namespace;
    /// requests without one bypass the cache.
    Tenant(TenantKeyPolicy),
}

/// Tower layer providing HTTP response caching backed by [`CacheBackend`]
/// and conditional request handling (`ETag`, `If-None-Match`, `If-Match`).
#[derive(Clone)]
pub struct HttpCacheLayer {
    backend: Arc<dyn CacheBackend>,
    config: HttpCacheConfig,
    scope: CacheScope,
}

impl HttpCacheLayer {
    /// Creates a cache that ignores tenant identity.
    pub fn anonymous(backend: Arc<dyn CacheBackend>, config: HttpCacheConfig) -> Self {
        Self {
            backend,
            config,
            scope: CacheScope::Anonymous,
        }
    }

    /// Creates a cache whose keys include the request tenant under
    /// `policy`'s namespace.
    ///
    /// A request without a resolved tenant is never cached, so it can never
    /// read or populate another tenant's entry.
    ///
    /// The tenant policy is mandatory: there is no tenant-scoped constructor
    /// without one.
    ///
    /// ```compile_fail,E0061
    /// # use std::sync::Arc;
    /// # use rume_http::http_cache::{HttpCacheConfig, HttpCacheLayer};
    /// # fn backend() -> Arc<dyn rume_data::cache::CacheBackend> { unimplemented!() }
    /// // Missing the mandatory tenant policy: does not compile.
    /// let _ = HttpCacheLayer::tenant_scoped(backend(), HttpCacheConfig::default());
    /// ```
    pub fn tenant_scoped(
        backend: Arc<dyn CacheBackend>,
        config: HttpCacheConfig,
        policy: TenantKeyPolicy,
    ) -> Self {
        Self {
            backend,
            config,
            scope: CacheScope::Tenant(policy),
        }
    }

    /// Creates an anonymous cache with [`HttpCacheConfig::default()`].
    pub fn with_defaults(backend: Arc<dyn CacheBackend>) -> Self {
        Self::anonymous(backend, HttpCacheConfig::default())
    }
}

impl<S> Layer<S> for HttpCacheLayer {
    type Service = HttpCacheService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HttpCacheService {
            inner,
            backend: Arc::clone(&self.backend),
            config: self.config.clone(),
            scope: self.scope.clone(),
        }
    }
}

/// Tower service produced by [`HttpCacheLayer`].
#[derive(Clone)]
pub struct HttpCacheService<S> {
    inner: S,
    backend: Arc<dyn CacheBackend>,
    config: HttpCacheConfig,
    scope: CacheScope,
}

impl<S> Service<Request<Body>> for HttpCacheService<S>
where
    S: Service<Request<Body>> + Clone + Send + 'static,
    S::Response: IntoResponse,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let mut inner = self.inner.clone();
        // Why: swap `self.inner` with the clone so the polled-ready instance
        // handles this request per Tower's `Service` readiness contract.
        std::mem::swap(&mut self.inner, &mut inner);

        let backend = Arc::clone(&self.backend);
        let config = self.config.clone();
        let scope = self.scope.clone();

        Box::pin(async move {
            if matches!(scope, CacheScope::Tenant(_))
                && req
                    .extensions()
                    .get::<RequestIdentity>()
                    .and_then(|identity| identity.tenant())
                    .is_none()
            {
                // Fail closed: a tenant-scoped cache must never key without a tenant.
                return Ok(inner.call(req).await?.into_response());
            }
            let method = req.method().clone();
            let authority = match extract_request_authority(&req) {
                RequestAuthority::Present(auth) => Some(auth),
                RequestAuthority::Absent => None,
                // Why: multiple or malformed `Host` headers create proxy/origin ambiguity
                // (`RC-01`); fail closed by bypassing cache read and write completely.
                RequestAuthority::Ambiguous => {
                    return Ok(inner.call(req).await?.into_response());
                }
            };
            let gen_key = derive_generation_key(&req, authority.as_deref());

            if method == Method::GET || method == Method::HEAD {
                // Why: cheap request-only checks run before the generation lookup
                // (a backend round-trip) so bypassed requests never pay for it.
                let has_auth_headers = req.headers().contains_key(header::AUTHORIZATION)
                    || req.headers().contains_key(header::COOKIE);
                if !config.cache_authenticated && has_auth_headers {
                    return Ok(inner.call(req).await?.into_response());
                }

                let req_cc = parse_request_cache_control(req.headers());
                if req_cc.skip_read && req_cc.skip_write {
                    return Ok(inner.call(req).await?.into_response());
                }

                let generation = load_generation(backend.as_ref(), &gen_key).await;
                let cache_key =
                    derive_cache_key(&req, authority.as_deref(), &config, &scope, generation);
                let if_none_match = joined_header_values(req.headers(), &header::IF_NONE_MATCH);
                if !req_cc.skip_read
                    && let Ok(Some(raw)) = backend.get(&cache_key).await
                    && let Some(cached) = CachedHttpResponse::decode(&raw)
                {
                    if let Some(ref inm) = if_none_match
                        && etag_matches_weak(inm, &cached.etag)
                    {
                        return Ok(not_modified_response_from_cached(
                            &cached,
                            &config,
                            has_auth_headers,
                        ));
                    }
                    return Ok(response_from_cached(
                        cached,
                        method == Method::HEAD,
                        &config,
                        has_auth_headers,
                    ));
                }

                let res = inner.call(req).await?.into_response();
                if res.status() != StatusCode::OK
                    || !is_cacheable_response(res.headers(), &config.vary_headers)
                {
                    return Ok(res);
                }

                let effective_ttl = response_cache_ttl(res.headers(), config.ttl);
                let (mut parts, body) = res.into_parts();
                let bytes = match buffer_or_passthrough_body(
                    &parts.headers,
                    body,
                    MAX_CACHEABLE_BODY_BYTES,
                    method == Method::HEAD,
                )
                .await
                {
                    BufferedBody::Complete(bytes) => bytes,
                    BufferedBody::Passthrough(out_body) => {
                        return Ok(Response::from_parts(parts, out_body));
                    }
                    BufferedBody::StreamError => {
                        tracing::error!("failed to buffer a cacheable response body");
                        return Ok(rume_foundation::AppError::internal(
                            "failed to buffer response body",
                        )
                        .into_response());
                    }
                };

                // Why: Per RFC 9110 §9.3.2, a HEAD response must emit the same ETag as GET.
                // On a cold HEAD miss without a handler-provided ETag, the body is empty, so
                // synthesizing an ETag from `b""` would emit a bogus validator that disagrees
                // with GET. Only compute an ETag from buffered bytes for GET responses.
                let etag = parts
                    .headers
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string)
                    .or_else(|| {
                        (method != Method::HEAD).then(|| compute_etag(&bytes, config.weak_etags))
                    });

                if let Some(ref etag_val) = etag
                    && let Ok(val) = HeaderValue::from_str(etag_val)
                {
                    parts.headers.insert(header::ETAG, val);
                }
                apply_cache_headers(&mut parts.headers, &config, has_auth_headers);

                // Why: HEAD responses carry an empty body, so caching a HEAD miss
                // would poison the shared GET cache entry with an empty body and ETag.
                if method == Method::GET
                    && !req_cc.skip_write
                    && let Some(ref etag_val) = etag
                {
                    let serialized_headers = parts
                        .headers
                        .iter()
                        .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
                        .collect();

                    let cached = CachedHttpResponse {
                        status: parts.status.as_u16(),
                        headers: serialized_headers,
                        body: bytes.to_vec(),
                        etag: etag_val.clone(),
                    };
                    if let Some(encoded) = cached.encode() {
                        let _ = backend.set(&cache_key, encoded, Some(effective_ttl)).await;
                    }
                }

                if let Some(ref inm) = if_none_match
                    && let Some(ref etag_val) = etag
                    && etag_matches_weak(inm, etag_val)
                {
                    return Ok(not_modified_response_from_headers(
                        etag_val,
                        &parts.headers,
                        &config,
                        has_auth_headers,
                    ));
                }

                let out_body = if method == Method::HEAD {
                    Body::empty()
                } else {
                    Body::from(bytes)
                };
                return Ok(Response::from_parts(parts, out_body));
            }

            if !method.is_safe() {
                // Why: when `config.vary_headers` is non-empty, `cache_key` depends on request
                // headers that a mutating request may omit or send differently, so rejecting
                // `If-Match` against a single cached variant risks false-positive 412s or
                // checking the wrong representation. Delegate `If-Match` enforcement to the
                // inner handler which holds authoritative ETag state (`RC-02`).
                if config.vary_headers.is_empty()
                    && matches!(method, Method::PUT | Method::PATCH | Method::DELETE)
                {
                    match extract_header_values_strict(req.headers(), &header::IF_MATCH) {
                        StrictHeaderValues::InvalidUtf8 => {
                            return Ok(StatusCode::PRECONDITION_FAILED.into_response());
                        }
                        StrictHeaderValues::Present(if_match) => {
                            // Why: only an `If-Match` request needs the cache entry,
                            // so the generation lookup stays inside this branch.
                            let generation = load_generation(backend.as_ref(), &gen_key).await;
                            let cache_key = derive_cache_key(
                                &req,
                                authority.as_deref(),
                                &config,
                                &scope,
                                generation,
                            );
                            if let Ok(Some(raw)) = backend.get(&cache_key).await
                                && let Some(cached) = CachedHttpResponse::decode(&raw)
                                && !etag_matches_strong(&if_match, &cached.etag)
                            {
                                return Ok(StatusCode::PRECONDITION_FAILED.into_response());
                            }
                        }
                        StrictHeaderValues::Absent => {}
                    }
                }

                let res = inner.call(req).await?.into_response();
                if res.status().is_success() {
                    // Bumping the generation invalidates every cached variant,
                    // so no per-key delete or generation load is needed here.
                    bump_generation(backend.as_ref(), &gen_key, config.ttl).await;
                }
                return Ok(res);
            }

            Ok(inner.call(req).await?.into_response())
        })
    }
}
