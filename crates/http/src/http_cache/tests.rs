use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use rume_data::cache::InMemoryCacheBackend;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower::ServiceExt;

use super::body::MAX_CACHEABLE_BODY_BYTES;
use super::conditional::ConditionalRequestLayer;
use super::config::HttpCacheConfig;
use super::directives::{is_cacheable_response, response_cache_ttl};
use super::etag::{compute_etag, etag_matches_strong, etag_matches_weak};
use super::headers::{RequestAuthority, extract_request_authority};
use super::layer::HttpCacheLayer;
use super::policy::TenantKeyPolicy;

#[tokio::test]
async fn http_cache_returns_304_on_matching_if_none_match_and_caches_in_backend() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/items",
            get(move || {
                let hits = Arc::clone(&hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "hello-cache"
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::new().with_ttl(Duration::from_secs(60)),
        ));

    // First request: cache miss, inner handler called once.
    let res1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    let etag = res1
        .headers()
        .get(header::ETAG)
        .expect("missing ETag")
        .to_str()
        .unwrap()
        .to_string();
    assert!(res1.headers().get(header::CACHE_CONTROL).is_some());
    let body1 = to_bytes(res1.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body1[..], b"hello-cache");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Second request: served from cache, inner handler NOT called again.
    let res2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    assert_eq!(res2.headers().get(header::ETAG).unwrap(), etag.as_str());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Third request with If-None-Match: 304 Not Modified.
    let res3 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/items")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res3.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn conditional_if_match_returns_412_on_stale_etag() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let app = Router::new()
        .route("/resource/1", get(|| async { "v1" }))
        .route("/resource/1", put(|| async { "updated" }))
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    // Prime cache with GET.
    let get_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/resource/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    let current_etag = get_res
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Stale If-Match -> 412 Precondition Failed.
    let stale_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/resource/1")
                .header(header::IF_MATCH, "\"stale-etag\"")
                .body(Body::from("new"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stale_put.status(), StatusCode::PRECONDITION_FAILED);

    // Matching If-Match -> 200 OK.
    let ok_put = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/resource/1")
                .header(header::IF_MATCH, current_etag)
                .body(Body::from("new"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_put.status(), StatusCode::OK);
}

#[tokio::test]
async fn head_miss_does_not_poison_subsequent_get_cache() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/items",
            get(move || {
                let hits = Arc::clone(&hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "hello-cache"
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::new().with_ttl(Duration::from_secs(60)),
        ));

    // 1. Cold HEAD request: returns 200 with empty body, must NOT write to cache.
    let head_miss = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_miss.status(), StatusCode::OK);
    let head_miss_body = to_bytes(head_miss.into_body(), usize::MAX).await.unwrap();
    assert!(head_miss_body.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. Subsequent GET request: cache miss, populates cache with full body and correct ETag.
    let get_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_res.status(), StatusCode::OK);
    let expected_etag = compute_etag(b"hello-cache", false);
    assert_eq!(
        get_res.headers().get(header::ETAG).unwrap(),
        expected_etag.as_str()
    );
    let get_body = to_bytes(get_res.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&get_body[..], b"hello-cache");
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 3. Subsequent HEAD request (cache hit): serves empty body with the GET ETag.
    let head_hit = app
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(head_hit.status(), StatusCode::OK);
    assert_eq!(
        head_hit.headers().get(header::ETAG).unwrap(),
        expected_etag.as_str()
    );
    let head_hit_body = to_bytes(head_hit.into_body(), usize::MAX).await.unwrap();
    assert!(head_hit_body.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn authenticated_and_private_responses_are_never_replayed_to_other_callers() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let auth_hits = Arc::new(AtomicUsize::new(0));
    let auth_hits_clone = Arc::clone(&auth_hits);
    let cookie_hits = Arc::new(AtomicUsize::new(0));
    let cookie_hits_clone = Arc::clone(&cookie_hits);
    let private_hits = Arc::new(AtomicUsize::new(0));
    let private_hits_clone = Arc::clone(&private_hits);

    let app = Router::new()
        .route(
            "/auth-secret",
            get(move |req: Request<Body>| {
                let hits = Arc::clone(&auth_hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let auth = req
                        .headers()
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_owned();
                    format!("secret-{n}-{auth}")
                }
            }),
        )
        .route(
            "/login",
            get(move || {
                let hits = Arc::clone(&cookie_hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        [(header::SET_COOKIE, format!("sid=user-{n}; HttpOnly"))],
                        format!("logged-in-{n}"),
                    )
                }
            }),
        )
        .route(
            "/private",
            get(move || {
                let hits = Arc::clone(&private_hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        [(header::CACHE_CONTROL, "private, max-age=60")],
                        format!("private-{n}"),
                    )
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    // 1. Request with Authorization must bypass cache read/write.
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/auth-secret")
                .header(header::AUTHORIZATION, "Bearer alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r1.into_body(), usize::MAX).await.unwrap(),
        b"secret-1-Bearer alice".as_slice()
    );

    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/auth-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r2.into_body(), usize::MAX).await.unwrap(),
        b"secret-2-none".as_slice()
    );
    assert_eq!(auth_hits.load(Ordering::SeqCst), 2);

    // 2. Response with Set-Cookie must not be cached or replayed.
    let c1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        c1.headers().get(header::SET_COOKIE).unwrap(),
        "sid=user-1; HttpOnly"
    );
    let c2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        c2.headers().get(header::SET_COOKIE).unwrap(),
        "sid=user-2; HttpOnly"
    );
    assert_eq!(cookie_hits.load(Ordering::SeqCst), 2);

    // 3. Response with Cache-Control: private must not be cached or replayed.
    let p1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/private")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(p1.into_body(), usize::MAX).await.unwrap(),
        b"private-1".as_slice()
    );
    let p2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/private")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(p2.into_body(), usize::MAX).await.unwrap(),
        b"private-2".as_slice()
    );
    assert_eq!(private_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn large_body_exceeding_max_cacheable_bytes_passes_through_without_500() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let large_size = MAX_CACHEABLE_BODY_BYTES + 1024 * 1024; // 9 MiB

    let app = Router::new()
        .route(
            "/large-known",
            get(move || async move { vec![b'x'; large_size] }),
        )
        .route(
            "/large-stream",
            get(move || async move {
                let chunk = vec![b'y'; 1024 * 1024];
                let stream = futures_util::stream::iter(
                    (0..9).map(move |_| Ok::<_, std::convert::Infallible>(chunk.clone())),
                );
                Body::from_stream(stream)
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let res_known = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/large-known")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_known.status(), StatusCode::OK);
    let body_known = to_bytes(res_known.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body_known.len(), large_size);

    let res_stream = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/large-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_stream.status(), StatusCode::OK);
    let body_stream = to_bytes(res_stream.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body_stream.len(), 9 * 1024 * 1024);
}

#[tokio::test]
async fn put_with_if_match_wildcard_on_cold_cache_reaches_inner_handler() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let put_hits = Arc::new(AtomicUsize::new(0));
    let put_hits_clone = Arc::clone(&put_hits);

    let app = Router::new()
        .route(
            "/resource/cold",
            put(move || {
                let hits = Arc::clone(&put_hits_clone);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    "updated-cold"
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let res = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/resource/cold")
                .header(header::IF_MATCH, "*")
                .body(Body::from("payload"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(put_hits.load(Ordering::SeqCst), 1);
}

/// Adds both the legacy tenant extension (read by the handler) and the
/// transport-agnostic identity (read by the cache key).
fn with_tenant(req: &mut Request<Body>, id: &str) {
    let mut identity = rume_foundation::identity::RequestIdentity::new();
    identity.set_tenant(Some(
        rume_foundation::identity::TenantId::new(id).expect("valid tenant id"),
    ));
    req.extensions_mut().insert(identity);
}

#[tokio::test]
async fn tenant_isolation_and_multi_value_headers_are_preserved() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/tenant-items",
            get(move |req: Request<Body>| {
                let hits = Arc::clone(&hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let tenant = req
                        .extensions()
                        .get::<rume_foundation::identity::RequestIdentity>()
                        .and_then(|identity| identity.tenant())
                        .map(|tenant| tenant.as_str().to_string())
                        .unwrap_or_else(|| "none".to_string());
                    let mut res = Response::new(Body::from(format!("{tenant}-{n}")));
                    res.headers_mut().append(
                        HeaderName::from_static("x-multi"),
                        HeaderValue::from_static("one"),
                    );
                    res.headers_mut().append(
                        HeaderName::from_static("x-multi"),
                        HeaderValue::from_static("two"),
                    );
                    res
                }
            }),
        )
        .layer(HttpCacheLayer::tenant_scoped(
            backend,
            HttpCacheConfig::default(),
            TenantKeyPolicy::new("test").expect("valid namespace"),
        ));

    let mut req_a = Request::builder()
        .method(Method::GET)
        .uri("/tenant-items")
        .body(Body::empty())
        .unwrap();
    with_tenant(&mut req_a, "tenant-a");
    let res_a = app.clone().oneshot(req_a).await.unwrap();
    assert_eq!(
        to_bytes(res_a.into_body(), usize::MAX).await.unwrap(),
        b"tenant-a-1".as_slice()
    );

    let mut req_b = Request::builder()
        .method(Method::GET)
        .uri("/tenant-items")
        .body(Body::empty())
        .unwrap();
    with_tenant(&mut req_b, "tenant-b");
    let res_b = app.clone().oneshot(req_b).await.unwrap();
    assert_eq!(
        to_bytes(res_b.into_body(), usize::MAX).await.unwrap(),
        b"tenant-b-2".as_slice()
    );

    // Cached hit for tenant-a preserves multi-value headers.
    let mut req_a2 = Request::builder()
        .method(Method::GET)
        .uri("/tenant-items")
        .body(Body::empty())
        .unwrap();
    with_tenant(&mut req_a2, "tenant-a");
    let res_a2 = app.oneshot(req_a2).await.unwrap();
    let multi: Vec<&str> = res_a2
        .headers()
        .get_all("x-multi")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(multi, vec!["one", "two"]);
    assert_eq!(
        to_bytes(res_a2.into_body(), usize::MAX).await.unwrap(),
        b"tenant-a-1".as_slice()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn mid_stream_error_is_not_silently_truncated_to_200_ok() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let cache_app = Router::new()
        .route(
            "/boom",
            get(|| async {
                let stream = futures_util::stream::iter(vec![
                    Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(
                        b"partial",
                    )),
                    Err(std::io::Error::other("upstream disconnect")),
                ]);
                Body::from_stream(stream)
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let res = cache_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/boom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let cond_app = Router::new()
        .route(
            "/boom",
            get(|| async {
                let stream = futures_util::stream::iter(vec![
                    Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(
                        b"partial",
                    )),
                    Err(std::io::Error::other("upstream disconnect")),
                ]);
                Body::from_stream(stream)
            }),
        )
        .layer(ConditionalRequestLayer::new());

    let cond_res = cond_app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/boom")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cond_res.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn large_9mib_response_through_conditional_request_layer_returns_200() {
    let large_size = MAX_CACHEABLE_BODY_BYTES + 1024 * 1024; // 9 MiB
    let app = Router::new()
        .route(
            "/large-known",
            get(move || async move { vec![b'z'; large_size] }),
        )
        .route(
            "/large-stream",
            get(move || async move {
                let chunk = vec![b'w'; 1024 * 1024];
                let stream = futures_util::stream::iter(
                    (0..9).map(move |_| Ok::<_, std::convert::Infallible>(chunk.clone())),
                );
                Body::from_stream(stream)
            }),
        )
        .layer(ConditionalRequestLayer::new());

    let res_known = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/large-known")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_known.status(), StatusCode::OK);
    let body_known = to_bytes(res_known.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body_known.len(), large_size);

    let res_stream = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/large-stream")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_stream.status(), StatusCode::OK);
    let body_stream = to_bytes(res_stream.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body_stream.len(), 9 * 1024 * 1024);
}

#[tokio::test]
async fn cache_authenticated_isolates_users_and_never_emits_public() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/me",
            get(move |req: Request<Body>| {
                let hits = Arc::clone(&hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let auth = req
                        .headers()
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("anon")
                        .to_owned();
                    format!("user={auth},hit={n}")
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default().with_cache_authenticated(true),
        ));

    let r_alice1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/me")
                .header(header::AUTHORIZATION, "Bearer alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_alice1.status(), StatusCode::OK);
    let cc_alice1 = r_alice1
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        !cc_alice1.contains("public"),
        "authenticated response must never emit public Cache-Control: {cc_alice1}"
    );
    assert!(
        cc_alice1.contains("private"),
        "authenticated response should emit private Cache-Control: {cc_alice1}"
    );
    assert_eq!(
        to_bytes(r_alice1.into_body(), usize::MAX).await.unwrap(),
        b"user=Bearer alice,hit=1".as_slice()
    );

    let r_bob = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/me")
                .header(header::AUTHORIZATION, "Bearer bob")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bob.status(), StatusCode::OK);
    let cc_bob = r_bob
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(!cc_bob.contains("public"));
    assert_eq!(
        to_bytes(r_bob.into_body(), usize::MAX).await.unwrap(),
        b"user=Bearer bob,hit=2".as_slice()
    );

    // Second request for alice hits alice's isolated cache entry.
    let r_alice2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/me")
                .header(header::AUTHORIZATION, "Bearer alice")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cc_alice2 = r_alice2
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(!cc_alice2.contains("public"));
    assert_eq!(
        to_bytes(r_alice2.into_body(), usize::MAX).await.unwrap(),
        b"user=Bearer alice,hit=1".as_slice()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn response_vary_header_outside_config_vary_headers_bypasses_cache() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/localized",
            get(move |req: Request<Body>| {
                let hits = Arc::clone(&hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let lang = req
                        .headers()
                        .get(header::ACCEPT_LANGUAGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("en")
                        .to_owned();
                    (
                        [(header::VARY, "accept-language")],
                        format!("lang={lang},hit={n}"),
                    )
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/localized")
                .header(header::ACCEPT_LANGUAGE, "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r1.into_body(), usize::MAX).await.unwrap(),
        b"lang=en,hit=1".as_slice()
    );

    let r2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/localized")
                .header(header::ACCEPT_LANGUAGE, "fr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r2.into_body(), usize::MAX).await.unwrap(),
        b"lang=fr,hit=2".as_slice()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn cold_head_does_not_synthesize_empty_body_etag() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let app = Router::new()
        .route("/doc", get(|| async { "actual-document-body" }))
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let res = app
        .oneshot(
            Request::builder()
                .method(Method::HEAD)
                .uri("/doc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers().get(header::ETAG).is_none(),
        "cold HEAD without handler ETag must not synthesize a bogus empty-body ETag: {:?}",
        res.headers().get(header::ETAG)
    );
}

#[tokio::test]
async fn put_without_vary_header_invalidates_all_vary_variants() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let version = Arc::new(AtomicUsize::new(1));
    let v_get = Arc::clone(&version);
    let v_put = Arc::clone(&version);

    let app = Router::new()
        .route(
            "/doc",
            get(move |req: Request<Body>| {
                let v = Arc::clone(&v_get);
                async move {
                    let lang = req
                        .headers()
                        .get(header::ACCEPT_LANGUAGE)
                        .and_then(|val| val.to_str().ok())
                        .unwrap_or("default")
                        .to_owned();
                    format!("lang={lang},v={}", v.load(Ordering::SeqCst))
                }
            })
            .put(move || {
                let v = Arc::clone(&v_put);
                async move {
                    v.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default().with_vary_headers(vec![header::ACCEPT_LANGUAGE]),
        ));

    // Populate cache for Accept-Language: en and fr.
    let r_en1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/doc")
                .header(header::ACCEPT_LANGUAGE, "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_en1.into_body(), usize::MAX).await.unwrap(),
        b"lang=en,v=1".as_slice()
    );

    let r_fr1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/doc")
                .header(header::ACCEPT_LANGUAGE, "fr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_fr1.into_body(), usize::MAX).await.unwrap(),
        b"lang=fr,v=1".as_slice()
    );

    // PUT /doc WITHOUT Accept-Language header must invalidate BOTH en and fr variants.
    let r_put = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/doc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_put.status(), StatusCode::NO_CONTENT);

    let r_en2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/doc")
                .header(header::ACCEPT_LANGUAGE, "en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_en2.into_body(), usize::MAX).await.unwrap(),
        b"lang=en,v=2".as_slice()
    );

    let r_fr2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/doc")
                .header(header::ACCEPT_LANGUAGE, "fr")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_fr2.into_body(), usize::MAX).await.unwrap(),
        b"lang=fr,v=2".as_slice()
    );
}

#[tokio::test]
async fn multi_value_if_none_match_header_lines_match_etag() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let app = Router::new()
        .route("/multi", get(|| async { "payload" }))
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/multi")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let etag = r1
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // Send two separate If-None-Match header lines where the matching ETag is on the second line.
    let r2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/multi")
                .header(header::IF_NONE_MATCH, "\"unrelated-etag\"")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        r2.status(),
        StatusCode::NOT_MODIFIED,
        "second If-None-Match header line must be evaluated"
    );
}

#[tokio::test(start_paused = true)]
async fn expired_generation_key_never_resurrects_stale_cached_entry() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let version = Arc::new(AtomicUsize::new(1));
    let v_get = Arc::clone(&version);
    let v_put = Arc::clone(&version);

    let app = Router::new()
        .route(
            "/doc",
            get(move || {
                let v = v_get.load(Ordering::SeqCst);
                async move { format!("v{v}") }
            })
            .put(move || {
                let v_put = Arc::clone(&v_put);
                async move {
                    v_put.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::new().with_ttl(Duration::from_secs(10)),
        ));

    // t = 0s: PUT sets v=2 and writes gen_key (expires at t=20s).
    let r_put1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/doc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_put1.status(), StatusCode::NO_CONTENT);

    // t = 15s: GET caches "v2" under gen_1 (entry expires at t=25s).
    tokio::time::advance(Duration::from_secs(15)).await;
    let r_get1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/doc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_get1.into_body(), usize::MAX).await.unwrap(),
        b"v2".as_slice()
    );

    // t = 21s: gen_key expired at t=20s while the cached "v2" entry still lives until t=25s.
    // PUT bumps to v=3 and writes a fresh random UUID v4 generation token (never colliding with gen_1).
    tokio::time::advance(Duration::from_secs(6)).await;
    let r_put2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/doc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_put2.status(), StatusCode::NO_CONTENT);

    // GET at t=21s MUST return "v3" and never resurrect stale "v2".
    let r_get2 = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/doc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_get2.into_body(), usize::MAX).await.unwrap(),
        b"v3".as_slice()
    );
}

#[tokio::test]
async fn multi_host_isolation_and_duplicate_host_bypass() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/page",
            get(move |req: Request<Body>| {
                let hits = Arc::clone(&hits_clone);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let host = req
                        .headers()
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_string();
                    format!("{host}:{n}")
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    // Host A caches its own entry
    let r_a1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/page")
                .header(header::HOST, "alpha.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_a1.into_body(), usize::MAX).await.unwrap(),
        b"alpha.example.com:1".as_slice()
    );

    // Host B must NOT receive Host A's cached response
    let r_b1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/page")
                .header(header::HOST, "beta.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_b1.into_body(), usize::MAX).await.unwrap(),
        b"beta.example.com:2".as_slice()
    );

    // Duplicate Host headers must fail closed and bypass cache read/write
    let r_dup = app
        .oneshot(
            Request::builder()
                .uri("/page")
                .header(header::HOST, "alpha.example.com")
                .header(header::HOST, "beta.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_dup.into_body(), usize::MAX).await.unwrap(),
        b"alpha.example.com:3".as_slice()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn post_invalidates_cached_entries() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let version = Arc::new(AtomicUsize::new(1));
    let v_get = Arc::clone(&version);
    let v_post = Arc::clone(&version);

    let app = Router::new()
        .route(
            "/items",
            get(move || {
                let v = v_get.load(Ordering::SeqCst);
                async move { format!("v{v}") }
            })
            .post(move || {
                let v_post = Arc::clone(&v_post);
                async move {
                    v_post.fetch_add(1, Ordering::SeqCst);
                    StatusCode::CREATED
                }
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r1.into_body(), usize::MAX).await.unwrap(),
        b"v1".as_slice()
    );

    let r_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_post.status(), StatusCode::CREATED);

    let r2 = app
        .oneshot(
            Request::builder()
                .uri("/items")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r2.into_body(), usize::MAX).await.unwrap(),
        b"v2".as_slice()
    );
}

#[tokio::test]
async fn request_and_response_cache_control_directives_enforced() {
    let backend = Arc::new(InMemoryCacheBackend::new());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cc = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/res",
            get(move || {
                let hits = Arc::clone(&hits_cc);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    format!("hit-{n}")
                }
            }),
        )
        .route(
            "/zero-max-age",
            get(|| async { ([(header::CACHE_CONTROL, "public, max-age=0")], "fresh") }),
        )
        .route(
            "/non-utf8-cc",
            get(|| async {
                let mut res = "raw".into_response();
                res.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_bytes(b"public, \xff").unwrap(),
                );
                res
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    // 1. Request `Cache-Control: no-store` skips both read and write
    let r_ns = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/res")
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_ns.into_body(), usize::MAX).await.unwrap(),
        b"hit-1".as_slice()
    );

    // Subsequent normal GET must miss (because no-store did not write) and populate cache -> hit-2
    let r_norm = app
        .clone()
        .oneshot(Request::builder().uri("/res").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_norm.into_body(), usize::MAX).await.unwrap(),
        b"hit-2".as_slice()
    );

    // 2. Request `Cache-Control: no-cache` skips cache read and refreshes cache -> hit-3
    let r_nc = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/res")
                .header(header::CACHE_CONTROL, "no-cache")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_nc.into_body(), usize::MAX).await.unwrap(),
        b"hit-3".as_slice()
    );

    // Subsequent normal GET now sees refreshed `hit-3`
    let r_cached = app
        .clone()
        .oneshot(Request::builder().uri("/res").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        to_bytes(r_cached.into_body(), usize::MAX).await.unwrap(),
        b"hit-3".as_slice()
    );

    // 3. Response `Cache-Control: max-age=0` and non-UTF-8 `Cache-Control` are not cached
    let mut h_zero = axum::http::HeaderMap::new();
    h_zero.insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
    assert!(!is_cacheable_response(&h_zero, &[]));

    let mut h_smax = axum::http::HeaderMap::new();
    h_smax.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, s-maxage=0"),
    );
    assert!(!is_cacheable_response(&h_smax, &[]));

    let mut h_non_utf8 = axum::http::HeaderMap::new();
    h_non_utf8.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
    );
    assert!(!is_cacheable_response(&h_non_utf8, &[]));

    // 4. Positive response `s-maxage` / `max-age` clamps backend TTL
    let mut h_clamp = axum::http::HeaderMap::new();
    h_clamp.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=120, s-maxage=15"),
    );
    assert_eq!(
        response_cache_ttl(&h_clamp, Duration::from_secs(60)),
        Duration::from_secs(15)
    );
    let _ = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/zero-max-age")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let _ = app
        .oneshot(
            Request::builder()
                .uri("/non-utf8-cc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn etag_parsing_304_preserved_headers_and_authenticated_private_fallback() {
    // 1. Quote-aware ETag list parsing handles commas inside quoted ETags & rejects `W/W/"x"`
    assert!(etag_matches_weak(r#""a,b", "c""#, r#""a,b""#));
    assert!(etag_matches_strong(r#""a,b", "c""#, r#""a,b""#));
    assert!(!etag_matches_weak(r#"W/W/"x""#, r#""x""#));
    assert!(!etag_matches_weak(r#"W/W/"x""#, r#""x""#));
    assert!(!etag_matches_strong(r#"W/W/"x""#, r#""x""#));
    // RFC 9110 13.1.1: `*` matches any current representation, weak or strong.
    assert!(etag_matches_strong("*", r#"W/"v1""#));
    assert!(etag_matches_strong("*", r#""v1""#));
    assert!(!etag_matches_strong(r#"W/"v1""#, r#"W/"v1""#));

    // 2. 304 Not Modified preserves RFC 9110 §15.4.5 headers (Expires, Content-Location, Date)
    let backend = Arc::new(InMemoryCacheBackend::new());
    let app = Router::new()
        .route(
            "/meta",
            get(|| async {
                (
                    [
                        (header::EXPIRES, "Wed, 21 Oct 2030 07:28:00 GMT"),
                        (header::CONTENT_LOCATION, "/meta?v=1"),
                        (header::DATE, "Wed, 21 Oct 2026 07:28:00 GMT"),
                    ],
                    "body",
                )
            }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::new()
                .with_cache_authenticated(true)
                .without_cache_control(),
        ));

    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/meta")
                .header(header::AUTHORIZATION, "Bearer tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    // 3. Authenticated response with `without_cache_control()` still emits `Cache-Control: private`
    assert_eq!(
        r1.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private")
    );
    let etag = r1
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let r2 = app
        .oneshot(
            Request::builder()
                .uri("/meta")
                .header(header::AUTHORIZATION, "Bearer tok")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        r2.headers()
            .get(header::EXPIRES)
            .and_then(|v| v.to_str().ok()),
        Some("Wed, 21 Oct 2030 07:28:00 GMT")
    );
    assert_eq!(
        r2.headers()
            .get(header::CONTENT_LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/meta?v=1")
    );
    assert_eq!(
        r2.headers().get(header::DATE).and_then(|v| v.to_str().ok()),
        Some("Wed, 21 Oct 2026 07:28:00 GMT")
    );
    assert_eq!(
        r2.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private")
    );
}

#[tokio::test]
async fn p2_16_conditional_304_preserves_headers_empty_host_is_ambiguous_and_non_utf8_if_match_412()
{
    // 1. ConditionalRequestLayer 304 must preserve RFC 9110 §15.4.5 headers.
    let cond_app = Router::new()
        .route(
            "/doc",
            get(|| async {
                (
                    [
                        (header::CACHE_CONTROL, "public, max-age=120"),
                        (header::VARY, "Accept-Encoding"),
                        (header::EXPIRES, "Wed, 21 Oct 2030 07:28:00 GMT"),
                        (header::DATE, "Wed, 21 Oct 2026 07:28:00 GMT"),
                    ],
                    "hello-doc",
                )
            }),
        )
        .layer(ConditionalRequestLayer::new());

    let r1 = cond_app
        .clone()
        .oneshot(Request::builder().uri("/doc").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let etag = r1
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let r2 = cond_app
        .oneshot(
            Request::builder()
                .uri("/doc")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        r2.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=120")
    );
    assert_eq!(
        r2.headers().get(header::VARY).and_then(|v| v.to_str().ok()),
        Some("Accept-Encoding")
    );
    assert_eq!(
        r2.headers()
            .get(header::EXPIRES)
            .and_then(|v| v.to_str().ok()),
        Some("Wed, 21 Oct 2030 07:28:00 GMT")
    );
    assert_eq!(
        r2.headers().get(header::DATE).and_then(|v| v.to_str().ok()),
        Some("Wed, 21 Oct 2026 07:28:00 GMT")
    );

    // 2. Empty/whitespace `Host:` header must be treated as Ambiguous (not Present("")).
    let empty_host_req = Request::builder()
        .uri("/item")
        .header(header::HOST, "   ")
        .body(Body::empty())
        .unwrap();
    assert!(matches!(
        extract_request_authority(&empty_host_req),
        RequestAuthority::Ambiguous
    ));

    // 3. Non-UTF-8 `If-Match` header must return 412 Precondition Failed (never fail open).
    let backend = Arc::new(InMemoryCacheBackend::new());
    let cache_app = Router::new()
        .route(
            "/item",
            get(|| async { "v1" }).put(|| async { StatusCode::OK }),
        )
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::default(),
        ));

    let _ = cache_app
        .clone()
        .oneshot(Request::builder().uri("/item").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let bad_if_match = HeaderValue::from_bytes(b"\"bad-\xff-etag\"").unwrap();
    let put_res = cache_app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/item")
                .header(header::IF_MATCH, bad_if_match)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::PRECONDITION_FAILED);
}

#[test]
fn cached_response_binary_envelope_round_trips_and_stays_compact() {
    use super::response::CachedHttpResponse;

    // Includes every byte value, so the body is not valid UTF-8.
    let body: Vec<u8> = (0..10 * 1024).map(|i| (i % 256) as u8).collect();
    let cached = CachedHttpResponse {
        status: 200,
        headers: vec![(
            "content-type".to_string(),
            b"application/octet-stream".to_vec(),
        )],
        body: body.clone(),
        etag: "\"v1\"".to_string(),
    };

    let encoded = cached.encode().expect("encode");
    assert!(
        encoded.len() < 11 * 1024,
        "a 10 KiB body must not expand beyond 11 KiB, got {}",
        encoded.len()
    );

    let decoded = CachedHttpResponse::decode(&encoded).expect("round trip");
    assert_eq!(decoded.body, body, "binary body must survive byte-for-byte");
    assert_eq!(decoded.status, 200);
    assert_eq!(decoded.etag, "\"v1\"");
    assert_eq!(decoded.headers, cached.headers);

    // Corrupt or unknown-version bytes are a cache miss, never a panic.
    let mut unknown = encoded.clone();
    unknown[0] = 99;
    assert!(CachedHttpResponse::decode(&unknown).is_none());
    assert!(CachedHttpResponse::decode(&encoded[..6]).is_none());
}

#[tokio::test]
async fn post_skips_the_generation_lookup() {
    use rume_data::cache::backend::BoxFuture;
    use rume_data::cache::{CacheBackend, CacheError};

    #[derive(Debug)]
    struct CountingBackend {
        inner: InMemoryCacheBackend,
        gets: Arc<AtomicUsize>,
    }

    impl CacheBackend for CountingBackend {
        fn get(&self, key: &str) -> BoxFuture<'_, Result<Option<Vec<u8>>, CacheError>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            self.inner.get(key)
        }

        fn set(
            &self,
            key: &str,
            value: Vec<u8>,
            ttl: Option<Duration>,
        ) -> BoxFuture<'_, Result<(), CacheError>> {
            self.inner.set(key, value, ttl)
        }

        fn set_with_tags(
            &self,
            key: &str,
            value: Vec<u8>,
            tags: &[&str],
            ttl: Option<Duration>,
        ) -> BoxFuture<'_, Result<(), CacheError>> {
            self.inner.set_with_tags(key, value, tags, ttl)
        }

        fn delete(&self, key: &str) -> BoxFuture<'_, Result<bool, CacheError>> {
            self.inner.delete(key)
        }

        fn exists(&self, key: &str) -> BoxFuture<'_, Result<bool, CacheError>> {
            self.inner.exists(key)
        }

        fn invalidate_tag_keys(&self, tag: &str) -> BoxFuture<'_, Result<Vec<String>, CacheError>> {
            self.inner.invalidate_tag_keys(tag)
        }

        fn clear(&self) -> BoxFuture<'_, Result<(), CacheError>> {
            self.inner.clear()
        }

        fn ping(&self) -> BoxFuture<'_, Result<(), CacheError>> {
            self.inner.ping()
        }
    }

    let gets = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(CountingBackend {
        inner: InMemoryCacheBackend::new(),
        gets: Arc::clone(&gets),
    });
    let app = Router::new()
        .route("/mutate", axum::routing::post(|| async { "ok" }))
        .layer(HttpCacheLayer::anonymous(
            backend,
            HttpCacheConfig::new().with_ttl(Duration::from_secs(60)),
        ));

    let res = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mutate")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        gets.load(Ordering::SeqCst),
        0,
        "a POST must not pay for a generation lookup"
    );
}

proptest::proptest! {
    #[test]
    fn distinct_tenants_never_share_a_cache_key(
        a in "[A-Za-z0-9_-]{1,64}",
        b in "[A-Za-z0-9_-]{1,64}",
    ) {
        proptest::prop_assume!(a != b);
        let config = HttpCacheConfig::default();
        let policy = TenantKeyPolicy::new("test").expect("valid namespace");
        let scope = super::layer::CacheScope::Tenant(policy);
        let mut req_a = Request::builder()
            .method(Method::GET)
            .uri("/same/path?q=1")
            .body(Body::empty())
            .unwrap();
        with_tenant(&mut req_a, &a);
        let mut req_b = Request::builder()
            .method(Method::GET)
            .uri("/same/path?q=1")
            .body(Body::empty())
            .unwrap();
        with_tenant(&mut req_b, &b);
        proptest::prop_assert_ne!(
            super::cache_key::derive_cache_key(&req_a, None, &config, &scope, 0),
            super::cache_key::derive_cache_key(&req_b, None, &config, &scope, 0),
        );
    }
}
