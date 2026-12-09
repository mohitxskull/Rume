//! End-to-end qualification test for the Simple API application scenario.

use axum::http::StatusCode;
use rume::persistence::config::DatabaseConfig;
use rume::persistence::pool::DatabasePool;
use rume::persistence::sqlite::SqliteBackend;
use rume::testing::TestServer;
use serde_json::json;
use workbench_simple_api::{Item, build_app, migrator};

#[tokio::test]
async fn test_simple_api_lifecycle_validation_and_crud() {
    // 0. Verify Rume configuration system loads typed AppConfig from config/app.toml
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let app_cfg =
        workbench_simple_api::load_config(&manifest_dir).expect("load config from config/app.toml");
    assert_eq!(app_cfg.app_name, "simple-api");
    assert_eq!(app_cfg.port, 8080);

    let backend = SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite connects");
    let config = DatabaseConfig::new("memory://test");
    let pool = DatabasePool::new(backend, config);

    // Apply migrations
    let m = migrator();
    m.run_pending(pool.backend())
        .await
        .expect("migrations apply");

    let router = build_app(pool).await.expect("app builds");
    let server = TestServer::start(router).await.expect("test server starts");

    // 1. Health check
    let health = server.get("/health").await.expect("health check");
    health
        .assert_status(StatusCode::OK)
        .assert_text_equals("ok");

    // 2. Validation failure: title too short
    let invalid_body = json!({
        "title": "a", // min length is 3
        "price_cents": 500
    });
    let err_resp = server
        .post_json("/items", invalid_body.to_string())
        .await
        .expect("post invalid");
    err_resp.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 3. Validation failure: price 0 (min is 1)
    let invalid_price = json!({
        "title": "Valid Title",
        "price_cents": 0
    });
    let err_resp2 = server
        .post_json("/items", invalid_price.to_string())
        .await
        .expect("post invalid price");
    err_resp2.assert_status(StatusCode::UNPROCESSABLE_ENTITY);

    // 4. Create item successfully
    let valid_body = json!({
        "title": "Mechanical Keyboard",
        "description": "Ergonomic split keyboard with tactile switches",
        "price_cents": 14999
    });
    let create_resp = server
        .post_json("/items", valid_body.to_string())
        .await
        .expect("create item")
        .assert_status(StatusCode::CREATED);
    let created: Item = create_resp.json();
    assert_eq!(created.title, "Mechanical Keyboard");
    assert_eq!(created.price_cents, 14999);
    assert!(created.id.starts_with("item_"));

    // 5. Fetch item by ID
    let fetch_resp = server
        .get(&format!("/items/{}", created.id))
        .await
        .expect("fetch item")
        .assert_status(StatusCode::OK);
    let fetched: Item = fetch_resp.json();
    assert_eq!(fetched, created);

    // 6. List items
    let list_resp = server
        .get("/items")
        .await
        .expect("list items")
        .assert_status(StatusCode::OK);
    let items: Vec<Item> = list_resp.json();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0], created);

    // 7. Delete item
    let client = server.client();
    let delete_res = client
        .delete(server.url(&format!("/items/{}", created.id)))
        .send()
        .await
        .expect("delete item");
    assert_eq!(delete_res.status(), StatusCode::NO_CONTENT);

    // 8. Fetch deleted item returns 404
    let not_found = server
        .get(&format!("/items/{}", created.id))
        .await
        .expect("get deleted");
    not_found.assert_status(StatusCode::NOT_FOUND);

    server.shutdown().await.expect("server shuts down cleanly");
}

#[tokio::test]
async fn test_simple_api_renders_html_views_and_ui() {
    let backend = SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite connects");
    let pool = DatabasePool::new(backend, DatabaseConfig::new("memory://test"));
    migrator()
        .run_pending(pool.backend())
        .await
        .expect("migrations apply");

    let server = TestServer::start(build_app(pool).await.expect("app builds"))
        .await
        .expect("test server starts");

    let created = server
        .post_json(
            "/items",
            json!({ "title": "Desk Lamp", "price_cents": 2599 }).to_string(),
        )
        .await
        .expect("create item")
        .assert_status(StatusCode::CREATED);
    let created: Item = created.json();
    assert_eq!(created.title, "Desk Lamp");

    let page = server
        .get("/")
        .await
        .expect("index page")
        .assert_status(StatusCode::OK);
    let html = page.text();

    assert!(html.starts_with("<!DOCTYPE html>"), "full document: {html}");
    assert!(html.contains("<h1>Simple API</h1>"));
    assert!(html.contains("<caption>Items</caption>"));
    assert!(html.contains("Desk Lamp"));
    assert!(html.contains("25.99"));
    assert!(html.contains("role=\"status\""));
    assert!(html.contains("<label for=\"title\">Title</label>"));
    assert!(html.contains("aria-describedby=\"title-hint\""));
    assert!(html.contains("<button type=\"submit\">Create item</button>"));

    let quote = server
        .post_json(
            "/workflows/quote",
            json!({ "price_cents": 1000 }).to_string(),
        )
        .await
        .expect("quote workflow")
        .assert_status(StatusCode::OK);
    let quote: serde_json::Value = quote.json();
    assert_eq!(quote["subtotal"], 1000);
    assert_eq!(quote["tax"], 80);
    assert_eq!(quote["total"], 1080);

    let spec = server
        .get("/openapi.json")
        .await
        .expect("openapi document")
        .assert_status(StatusCode::OK);
    let spec: serde_json::Value = spec.json();
    assert_eq!(spec["openapi"], "3.1.0");
    assert!(spec["paths"]["/items"]["get"].is_object());
    assert!(spec["paths"]["/workflows/quote"]["post"].is_object());

    let graphql = server
        .post_json(
            "/graphql",
            json!({ "query": "{ items { title } }" }).to_string(),
        )
        .await
        .expect("graphql query")
        .assert_status(StatusCode::OK);
    let graphql: serde_json::Value = graphql.json();
    assert_eq!(graphql["data"]["items"][0]["title"], "Desk Lamp");

    // Realtime handshake: a signed ticket subscribes; no ticket is rejected.
    let ticket = workbench_simple_api::realtime_signer()
        .issue("tester", "default", Some("items".into()), 60)
        .expect("realtime ticket");
    let client = reqwest::Client::new();
    let sse = client
        .get(server.url(&format!("/sse/items?ticket={ticket}")))
        .send()
        .await
        .expect("sse handshake");
    assert_eq!(sse.status(), StatusCode::OK);
    assert!(
        sse.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"))
    );
    drop(sse);

    let unauthorized = client
        .get(server.url("/sse/items"))
        .send()
        .await
        .expect("unauthenticated sse");
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    server.shutdown().await.expect("server shuts down cleanly");
}

#[tokio::test]
async fn test_simple_api_serves_grpc_items() {
    use prost::Message;
    use tower::ServiceExt;

    let backend = SqliteBackend::in_memory()
        .await
        .expect("in-memory sqlite connects");
    let pool = DatabasePool::new(backend, DatabaseConfig::new("memory://test"));
    migrator()
        .run_pending(pool.backend())
        .await
        .expect("migrations apply");
    workbench_simple_api::Item::create()
        .id("item-1".to_string())
        .title("Desk Lamp".to_string())
        .price_cents(2599)
        .created_at(1)
        .execute(pool.backend())
        .await
        .expect("seed item");
    let app = build_app(pool).await.expect("app builds");

    let mut payload = Vec::new();
    workbench_simple_api::items_v1::ListRequest {}
        .encode(&mut payload)
        .expect("encode request");
    let mut framed = vec![0_u8];
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);

    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/items.v1.Items/List")
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(axum::body::Body::from(framed))
        .expect("grpc request");
    let response = app.oneshot(request).await.expect("grpc response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("grpc body");
    assert!(body.len() > 5, "framed response: {body:?}");
    let message =
        workbench_simple_api::items_v1::ListResponse::decode(&body[5..]).expect("decode response");
    assert_eq!(message.titles, vec!["Desk Lamp".to_string()]);
}
