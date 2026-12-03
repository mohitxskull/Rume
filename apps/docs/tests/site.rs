//! HTTP-level tests for the docs site.

use std::path::Path;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use rume_docs_site::{DocsSite, router};
use tower::ServiceExt;

fn site() -> DocsSite {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    DocsSite::load(root, "0.1.0", "test-sha").expect("docs index builds")
}

async fn get(app: Router, uri: &str) -> (StatusCode, String) {
    let response = app
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("infallible response");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        String::from_utf8(body.to_vec()).expect("utf-8 body"),
    )
}

#[tokio::test]
async fn landing_page_renders() {
    let (status, body) = get(router(site()), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Rume documentation"));
    assert!(body.contains("href=\"/docs\""));
}

#[tokio::test]
async fn docs_index_lists_pages() {
    let (status, body) = get(router(site()), "/docs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Documentation"));
    assert!(body.contains("Routing"));
    assert!(body.contains("href=\"/docs/guides/routing\""));
}

#[tokio::test]
async fn known_page_renders_title_and_body() {
    let (status, body) = get(router(site()), "/docs/guides/routing").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<title>Routing"));
    assert!(body.contains("<h1 id=\"routing\">Routing</h1>"));
    assert!(body.contains("RouteSpec"));
    assert!(
        !body.contains("title: Routing"),
        "frontmatter must be stripped"
    );
}

#[tokio::test]
async fn markdown_suffix_serves_the_same_page() {
    let (status, body) = get(router(site()), "/docs/guides/routing.md").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<h1 id=\"routing\">Routing</h1>"));
}

#[tokio::test]
async fn search_returns_a_matching_page() {
    let (status, body) = get(router(site()), "/search?q=RouteSpec").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("result"));
    assert!(body.contains("href=\"/docs/guides/routing"));
}

#[tokio::test]
async fn unknown_page_is_404() {
    let (status, body) = get(router(site()), "/docs/guides/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("Page not found"));
}

#[tokio::test]
async fn traversal_is_rejected() {
    for uri in [
        "/docs/%2e%2e/Cargo.toml",
        "/docs/guides/%2e%2e/%2e%2e/Cargo.toml",
        "/docs/..%2fCargo.toml",
    ] {
        let (status, _) = get(router(site()), uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} must be rejected");
    }
}
