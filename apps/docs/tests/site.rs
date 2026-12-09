//! HTTP-level tests for the docs site.

use std::path::Path;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use futures_util::StreamExt;
use rume_docs_site::{DocsSite, router};
use serde_json::Value;
use tower::ServiceExt;

fn site() -> DocsSite {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    DocsSite::load(root, "0.1.0", "test-sha").expect("docs index builds")
}

fn versioned_site() -> DocsSite {
    site().with_versions(["0.1", "0.2"])
}

async fn request(
    app: Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = app
        .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("infallible response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        headers,
        String::from_utf8(body.to_vec()).expect("utf-8 body"),
    )
}

async fn get(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    request(app, Method::GET, uri, &[], "").await
}

async fn get_response(
    app: Router,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut builder = Request::builder().method(Method::GET).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    app.oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("infallible response")
}

fn header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn content_type(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

async fn mcp(app: Router, body: &str) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, body) = request(
        app,
        Method::POST,
        "/docs/mcp",
        &[("content-type", "application/json")],
        body,
    )
    .await;
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body).expect("JSON-RPC response")
    };
    (status, headers, value)
}

#[tokio::test]
async fn landing_page_renders() {
    let (status, _, body) = get(router(site()), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Rume documentation"));
    assert!(body.contains("href=\"/docs\""));
}

#[tokio::test]
async fn docs_index_lists_pages() {
    let (status, _, body) = get(router(site()), "/docs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Documentation"));
    assert!(body.contains("Routing"));
    assert!(body.contains("href=\"/docs/guides/routing\""));
}

#[tokio::test]
async fn known_page_renders_title_and_body() {
    let (status, _, body) = get(router(site()), "/docs/guides/routing").await;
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
async fn versioned_routes_serve_the_same_tree() {
    let (status, _, body) = get(router(site()), "/docs/0.1/guides/routing").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<h1 id=\"routing\">Routing</h1>"));

    let (status, _, body) = get(router(versioned_site()), "/docs/0.2").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("href=\"/docs/0.2/guides/routing\""));
    assert!(body.contains("same <code>docs/</code> tree"));
}

#[tokio::test]
async fn latest_redirects_to_the_default_version() {
    let (status, headers, _) = get(router(site()), "/docs/latest/guides/routing").await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/docs/0.1/guides/routing")
    );

    let (status, headers, _) = get(router(site()), "/docs/latest").await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some("/docs/0.1")
    );
}

#[tokio::test]
async fn unknown_version_is_404_and_lists_supported_versions() {
    let (status, _, body) = get(router(versioned_site()), "/docs/9.9/guides/routing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("Unknown documentation version"));
    assert!(body.contains("href=\"/docs/0.1\""));
    assert!(body.contains("href=\"/docs/0.2\""));
}

#[tokio::test]
async fn version_selector_renders_in_the_layout() {
    let (_, _, body) = get(router(versioned_site()), "/docs/guides/routing").await;
    assert!(body.contains("aria-label=\"Documentation version\""));
    assert!(body.contains("href=\"/docs/0.1/guides/routing\""));
    assert!(body.contains("href=\"/docs/0.2/guides/routing\""));
    assert!(body.contains("href=\"/docs/latest/guides/routing\""));
    assert!(body.contains("aria-current=\"page\""));
}

#[tokio::test]
async fn markdown_suffix_returns_raw_markdown() {
    let (status, headers, body) = get(router(site()), "/docs/guides/routing.md").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "text/markdown; charset=utf-8");
    assert!(body.contains("# Routing"));
    assert!(!body.contains("<h1"));
    assert!(!body.contains("title: Routing"));
}

#[tokio::test]
async fn accept_header_negotiates_markdown() {
    let (status, headers, body) = request(
        router(site()),
        Method::GET,
        "/docs/guides/routing",
        &[("accept", "text/markdown, text/html;q=0.9")],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "text/markdown; charset=utf-8");
    assert!(body.contains("# Routing"));

    let (status, headers, body) = get(router(site()), "/docs/guides/routing").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("text/html"));
    assert!(body.contains("<h1 id=\"routing\">Routing</h1>"));
}

#[tokio::test]
async fn versioned_markdown_suffix_returns_raw_markdown() {
    let (status, headers, body) = get(router(site()), "/docs/0.1/guides/routing.md").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "text/markdown; charset=utf-8");
    assert!(body.contains("# Routing"));
}

#[tokio::test]
async fn llms_txt_is_served() {
    let (status, headers, body) = get(router(site()), "/llms.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("text/plain"));
    assert!(body.starts_with("# Rume"));
    assert!(body.contains("guides/routing.md"));
}

#[tokio::test]
async fn llms_full_is_deterministic_and_strips_frontmatter() {
    let (status, headers, first) = get(router(site()), "/llms-full.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("text/plain"));
    let (_, _, second) = get(router(site()), "/llms-full.txt").await;
    assert_eq!(
        first, second,
        "the concatenation order must be deterministic"
    );
    assert!(first.contains("RouteSpec"));
    assert!(
        !first.contains("title: Routing"),
        "frontmatter must be removed"
    );
    assert!(first.len() <= 512 * 1024, "llms-full.txt must stay bounded");
}

#[tokio::test]
async fn sitemap_lists_landing_docs_index_and_pages() {
    let (status, headers, body) = get(router(site()), "/sitemap.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("application/xml"));
    assert!(body.contains("<loc>https://rume.dev/</loc>"));
    assert!(body.contains("<loc>https://rume.dev/docs</loc>"));
    assert!(body.contains("<loc>https://rume.dev/docs/0.1/guides/routing</loc>"));
}

#[tokio::test]
async fn sitemap_uses_the_configured_base_url() {
    let site = site().with_base_url("https://docs.example.test/");
    let (status, _, body) = get(router(site), "/sitemap.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<loc>https://docs.example.test/docs/0.1/guides/routing</loc>"));
    assert!(!body.contains("docs.example.test//"));
}

#[tokio::test]
async fn robots_allows_agents_and_points_at_the_sitemap() {
    let (status, headers, body) = get(router(site()), "/robots.txt").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("text/plain"));
    assert!(body.contains("User-agent: *"));
    assert!(body.contains("Allow: /"));
    assert!(body.contains("Sitemap: https://rume.dev/sitemap.xml"));
}

#[tokio::test]
async fn search_returns_a_matching_page() {
    let (status, _, body) = get(router(site()), "/search?q=RouteSpec").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("result"));
    assert!(body.contains("href=\"/docs/guides/routing"));
}

#[tokio::test]
async fn unknown_page_is_404() {
    let (status, _, body) = get(router(site()), "/docs/guides/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("Page not found"));
}

#[tokio::test]
async fn traversal_is_rejected() {
    for uri in [
        "/docs/%2e%2e/Cargo.toml",
        "/docs/guides/%2e%2e/%2e%2e/Cargo.toml",
        "/docs/..%2fCargo.toml",
        "/docs/0.1/../../Cargo.toml",
    ] {
        let (status, _, _) = get(router(site()), uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} must be rejected");
    }
}

#[tokio::test]
async fn mcp_initialize_over_http() {
    let (status, headers, response) = mcp(
        router(site()),
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type(&headers).starts_with("application/json"));
    assert_eq!(response["result"]["serverInfo"]["name"], "rume-docs");
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
}

#[tokio::test]
async fn mcp_tools_list_and_search_docs() {
    let (status, _, response) = mcp(
        router(site()),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = response["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("name"))
        .collect();
    assert!(names.contains(&"search_docs"));

    let (status, _, response) = mcp(
        router(site()),
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_docs","arguments":{"query":"RouteSpec","limit":3}}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    let value: Value = serde_json::from_str(text).expect("tool JSON");
    assert!(!value["results"].as_array().expect("results").is_empty());
    assert_eq!(value["version"], "0.1.0");
}

#[tokio::test]
async fn mcp_accepts_batches() {
    let (status, _, response) = mcp(
        router(site()),
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let responses = response.as_array().expect("batch array");
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["result"], serde_json::json!({}));
}

#[tokio::test]
async fn mcp_invalid_json_is_400_with_a_parse_error() {
    let (status, headers, response) = mcp(router(site()), "not json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(content_type(&headers).starts_with("application/json"));
    assert_eq!(response["error"]["code"], -32700);
    assert_eq!(response["id"], Value::Null);
}

#[tokio::test]
async fn mcp_notification_only_payload_is_202() {
    let (status, _, response) = mcp(
        router(site()),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(response, Value::Null);
}

#[tokio::test]
async fn mcp_get_is_405_with_a_json_error() {
    let (status, headers, body) = get(router(site()), "/docs/mcp").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        headers.get(header::ALLOW).and_then(|v| v.to_str().ok()),
        Some("POST")
    );
    let value: Value = serde_json::from_str(&body).expect("JSON error");
    assert_eq!(value["error"]["code"], -32600);
}

#[tokio::test]
async fn mcp_get_with_sse_accept_streams_an_endpoint_event() {
    let response = get_response(
        router(site()),
        "/docs/mcp",
        &[("accept", "application/json, text/event-stream")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_type(response.headers()), "text/event-stream");
    assert_eq!(
        header_value(response.headers(), header::CACHE_CONTROL),
        Some("no-cache")
    );
    assert_eq!(
        header_value(response.headers(), header::CONNECTION),
        Some("keep-alive")
    );
    assert_eq!(
        header_value(response.headers(), header::VARY),
        Some("Accept")
    );

    let mut stream = response.into_body().into_data_stream();
    let chunk = stream.next().await.expect("initial event").expect("chunk");
    let chunk = String::from_utf8(chunk.to_vec()).expect("utf-8 SSE");
    assert!(chunk.contains("event: endpoint"), "{chunk}");
    assert!(chunk.contains("data: /docs/mcp"), "{chunk}");
    drop(stream);
}

#[tokio::test]
async fn mcp_get_without_sse_accept_is_405_with_allow() {
    let (status, headers, body) = request(
        router(site()),
        Method::GET,
        "/docs/mcp",
        &[("accept", "application/json")],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header_value(&headers, header::ALLOW), Some("POST"));
    let value: Value = serde_json::from_str(&body).expect("JSON error");
    assert_eq!(value["error"]["code"], -32600);
}

#[tokio::test]
async fn mcp_post_remains_stateless_after_sse_get() {
    let response = get_response(
        router(site()),
        "/docs/mcp",
        &[("accept", "text/event-stream")],
    )
    .await;
    drop(response.into_body());

    let (status, _, response) = mcp(
        router(site()),
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["result"]["serverInfo"]["name"], "rume-docs");
}

#[tokio::test]
async fn mcp_sse_stream_is_bounded_and_stops_when_dropped() {
    use futures_util::FutureExt;

    let response = get_response(
        router(site()),
        "/docs/mcp",
        &[("accept", "text/event-stream")],
    )
    .await;
    let mut stream = response.into_body().into_data_stream();
    let first = stream.next().await.expect("initial event").expect("chunk");
    assert!(String::from_utf8_lossy(&first).contains("event: endpoint"));

    // Keep-alives are 15s apart, so the next item is not ready on the first
    // poll: the stream is idle rather than buffering or busy-looping.
    assert!(
        stream.next().now_or_never().is_none(),
        "unexpected event before the keep-alive interval"
    );

    // Dropping the body (client disconnect) releases the stream and its timer.
    drop(stream);
}

#[tokio::test]
async fn llms_txt_supports_etag_revalidation() {
    let (status, headers, _) = get(router(site()), "/llms.txt").await;
    assert_eq!(status, StatusCode::OK);
    let etag = header_value(&headers, header::ETAG)
        .expect("llms.txt has an ETag")
        .to_string();
    assert!(header_value(&headers, header::CACHE_CONTROL).is_some());

    let (status, headers, body) = request(
        router(site()),
        Method::GET,
        "/llms.txt",
        &[("if-none-match", &etag)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(header_value(&headers, header::ETAG), Some(etag.as_str()));
    assert!(body.is_empty());
}

#[tokio::test]
async fn markdown_suffix_supports_etag_revalidation() {
    let (status, headers, _) = get(router(site()), "/docs/guides/routing.md").await;
    assert_eq!(status, StatusCode::OK);
    let etag = header_value(&headers, header::ETAG)
        .expect("markdown has an ETag")
        .to_string();

    // A strong form of the same opaque tag must still match (weak comparison).
    let strong = etag.trim_start_matches("W/");
    let (status, _, body) = request(
        router(site()),
        Method::GET,
        "/docs/guides/routing.md",
        &[("if-none-match", strong)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
}

#[tokio::test]
async fn negotiated_markdown_sends_vary_accept_and_supports_etag() {
    let (status, headers, _) = request(
        router(site()),
        Method::GET,
        "/docs/guides/routing",
        &[("accept", "text/markdown")],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type(&headers), "text/markdown; charset=utf-8");
    assert_eq!(header_value(&headers, header::VARY), Some("Accept"));
    let etag = header_value(&headers, header::ETAG)
        .expect("negotiated markdown has an ETag")
        .to_string();

    let (status, _, body) = request(
        router(site()),
        Method::GET,
        "/docs/guides/routing",
        &[("accept", "text/markdown"), ("if-none-match", &etag)],
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
}

#[tokio::test]
async fn agent_text_is_compressed_when_accepted() {
    let response = get_response(
        router(site()),
        "/llms-full.txt",
        &[("accept-encoding", "gzip")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_value(response.headers(), header::CONTENT_ENCODING),
        Some("gzip")
    );
    let vary = header_value(response.headers(), header::VARY).unwrap_or_default();
    assert!(
        vary.to_ascii_lowercase().contains("accept-encoding"),
        "{vary}"
    );
}

#[tokio::test]
async fn agent_text_endpoints_are_cacheable() {
    for uri in ["/llms.txt", "/llms-full.txt", "/sitemap.xml", "/robots.txt"] {
        let (status, headers, _) = get(router(site()), uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(
            header_value(&headers, header::ETAG).is_some(),
            "{uri} must send an ETag"
        );
        assert!(
            header_value(&headers, header::CACHE_CONTROL).is_some(),
            "{uri} must send Cache-Control"
        );
    }
}

#[tokio::test]
async fn mcp_traversal_is_rejected() {
    let (status, _, response) = mcp(
        router(site()),
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_doc","arguments":{"path":"../Cargo.toml"}}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["error"]["code"], -32010);
    assert!(response["error"]["data"]["help"].is_string());
}

#[tokio::test]
async fn ui_showcase_renders_the_component_primitives() {
    let (status, _, body) = get(router(site()), "/ui").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<h1>UI primitives</h1>"));
    assert!(body.contains("<button type=\"submit\">Submit</button>"));
    assert!(body.contains("aria-describedby=\"email-hint\""));
    assert!(body.contains("<th scope=\"col\">Title</th>"));
    assert!(body.contains("aria-labelledby=\"example-title\""));
}

#[tokio::test]
async fn every_top_nav_link_is_served() {
    let (_, _, landing) = get(router(site()), "/").await;
    let nav = landing
        .split("<nav aria-label=\"Site\">")
        .nth(1)
        .and_then(|rest| rest.split("</nav>").next())
        .expect("site nav");
    let hrefs: Vec<&str> = nav
        .split("href=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert!(
        hrefs.contains(&"/ui"),
        "top nav should link the UI showcase: {hrefs:?}"
    );
    for href in hrefs {
        let (status, _, _) = get(router(site()), href).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "top-nav link {href} must return 200"
        );
    }
}
