---
title: Testing
description: TestApp, TestServer, builder-backed lifecycle tests, and deterministic test practices.
tags: [testing, testapp, testserver, integration, determinism]
crate: rume-testing
capability: testing
version: 0.1
summary: With the testing feature, rume::testing provides TestApp for in-memory Tower requests and TestServer for a real ephemeral TCP server. Both can be built from a RumeBuilder so module startup and shutdown hooks execute, and tests are expected to be deterministic without sleeps or ignored cases.
---

# Testing

Enable the `testing` feature to use `rume::testing`. It re-exports
`rume-testing`: `TestApp`, `TestServer`, `TestResponse`, and declarative
module/database harnesses.

## In-memory requests with TestApp

```rust
use rume::testing::TestApp;

#[tokio::test]
async fn health_ok() {
    let app = TestApp::new(
        rume::Router::new().get("/health", || async { "ok" }),
    );

    let res = app.get_res("/health").await;
    assert!(res.status().is_success());
    assert_eq!(res.text(), "ok");
}
```

`TestApp::get` returns an Axum `Response`; fluent helpers such as `get_res`
return a `TestResponse` with status and body assertions.

## Full lifecycle with TestServer

`TestServer` binds `127.0.0.1:0` and serves over real sockets, exercising
keep-alive, streaming, and graceful shutdown.

```rust
use rume::testing::{TestApp, TestServer};

#[tokio::test]
async fn serves_over_tcp() -> Result<(), Box<dyn std::error::Error>> {
    let router = rume::Router::new().get("/health", || async { "ok" });
    let app = TestApp::new(router);
    let server = TestServer::from_app(app).await?;

    let res = server.get("/health").await?;
    assert!(res.status().is_success());

    server.shutdown().await?;
    Ok(())
}
```

`TestApp::from_builder` runs module startup hooks and attaches lifecycle
teardown. Dropping the app or server runs module `on_shutdown` hooks in reverse
topological order.

## Test harnesses

The `rume::module` re-exports include `ModuleHarness`, `ModuleTestHarness`, and
`RumeTestHarness` for database-backed modules. Container-backed suites live
under `crates/core/tests/containers/` in this repository and run in CI.

## Determinism rules

- Prefer `Notify` barriers, poll-until helpers, `tokio::time::pause()`, and
  backdated database rows over sleeps.
- No `#[ignore]` tests.
- Isolate or delete expired queue/outbox rows between subtests.
- Assert on full row state, not only an id, when editing container tests.

## Running tests

```bash
cargo test -j 2 --workspace --lib --all-features
cargo test -j 2 -p rume --test integration --all-features
cargo test -j 2 -p rume-cli
```

## Related

- [Lifecycle](../concepts/lifecycle.md)
- [Persistence](persistence.md)
