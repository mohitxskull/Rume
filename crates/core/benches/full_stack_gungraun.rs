//! Instruction-count comparison of a realistic Rume HTTP pipeline against raw
//! Axum + Tower.
//!
//! Why gungraun: wall-clock comparisons of a fast in-process router are noisy.
//! Callgrind instruction counts are deterministic, so a regression in framework
//! overhead is visible even on a shared CI machine.
//!
//! Runs under `cargo bench -p rume --bench full_stack_gungraun --all-features`
//! (requires Valgrind) and is advisory in CI.

#![forbid(unsafe_code)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use gungraun::prelude::*;
use rume::Rume;
use rume::testing::{RumeTestingExt, TestApp};
use tower::ServiceExt;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn request() -> Request<Body> {
    Request::builder()
        .uri("/orders/42")
        .header("accept", "application/json")
        .body(Body::empty())
        .expect("valid request")
}

async fn raw_header_middleware(req: Request<Body>, next: Next) -> Response {
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert("x-bench", axum::http::HeaderValue::from_static("1"));
    response
}

fn raw_setup() -> (tokio::runtime::Runtime, Router) {
    let router = Router::new()
        .route("/orders/{id}", get(|| async { "ok" }))
        .layer(middleware::from_fn(raw_header_middleware));
    (runtime(), router)
}

fn rume_setup() -> (tokio::runtime::Runtime, TestApp) {
    // `Rume::new()` assembles the production stack: observability and request
    // IDs, body limits, catch-panic, timeouts, health routes and routing.
    let app = Rume::new()
        .get("/orders/{id}", || async { "ok" })
        .test_app()
        .expect("test app");
    (runtime(), app)
}

#[library_benchmark]
#[bench::raw_axum_tower(setup = raw_setup)]
fn raw_axum_tower((rt, router): (tokio::runtime::Runtime, Router)) -> StatusCode {
    rt.block_on(async move {
        router
            .oneshot(request())
            .await
            .expect("infallible response")
            .status()
    })
}

#[library_benchmark]
#[bench::rume_pipeline(setup = rume_setup)]
fn rume_pipeline((rt, app): (tokio::runtime::Runtime, TestApp)) -> StatusCode {
    rt.block_on(async move { app.request(request()).await.status() })
}

library_benchmark_group!(
    name = full_stack,
    benchmarks = [raw_axum_tower, rume_pipeline]
);

main!(library_benchmark_groups = full_stack);
