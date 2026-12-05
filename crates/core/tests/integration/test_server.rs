//! Live TCP TestServer integration suite.
//!
//! Validates:
//! - Ephemeral TCP socket binding and external client requests
//! - Full Rume middleware execution (ObservabilityLayer, W3C TraceContext, RequestId)
//! - JSON request and response round-tripping
//! - Persistent connections (keep-alive)
//! - Chunked responses and streaming bodies
//! - Large request and response bodies
//! - Client disconnect during response streaming
//! - Graceful TCP server shutdown with active in-flight requests

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use futures_util::stream;
use rume::app::Rume;
use rume::testing::TestServer;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct GreetingRequest {
    name: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct GreetingResponse {
    greeting: String,
}

#[tokio::test]
async fn live_test_server_exercises_middleware_and_sockets() {
    let app = Rume::new().route("/health", get(|| async { "ok" })).route(
        "/greet",
        post(|Json(req): Json<GreetingRequest>| async move {
            Json(GreetingResponse {
                greeting: format!("Hello, {}!", req.name),
            })
        }),
    );

    let server = TestServer::from_builder(app)
        .await
        .expect("start live test server from builder");

    assert!(server.local_addr().port() > 0);

    // 1. Verify GET over real TCP with middleware
    let health_resp = server
        .get("/health")
        .await
        .expect("get request succeeds")
        .assert_status(StatusCode::OK)
        .assert_text_equals("ok");

    // Observability middleware injects x-request-id
    assert!(health_resp.headers().contains_key("x-request-id"));
    assert!(health_resp.headers().contains_key("traceparent"));

    // 2. Verify POST JSON over real TCP
    let greet_resp = server
        .post_json("/greet", r#"{"name":"Rume Developer"}"#)
        .await
        .expect("post json succeeds")
        .assert_status(StatusCode::OK)
        .assert_header("content-type", "application/json");

    let greeting: GreetingResponse = greet_resp.json();
    assert_eq!(
        greeting,
        GreetingResponse {
            greeting: "Hello, Rume Developer!".to_string(),
        }
    );

    // 3. Gracefully shutdown the server
    server.shutdown().await.expect("graceful shutdown succeeds");
}

#[tokio::test]
async fn test_persistent_connections_keep_alive() {
    use std::collections::BTreeSet;
    use std::net::SocketAddr;
    use std::sync::Mutex;

    use axum::extract::ConnectInfo;

    // Why: "ten requests succeeded" says nothing about keep-alive; record the
    // peer port of every request and require exactly one TCP connection.
    let peer_ports = Arc::new(Mutex::new(BTreeSet::new()));
    let handler_ports = Arc::clone(&peer_ports);
    let app = Rume::new().route(
        "/ping",
        get(move |ConnectInfo(addr): ConnectInfo<SocketAddr>| {
            let ports = Arc::clone(&handler_ports);
            async move {
                ports.lock().expect("ports lock").insert(addr.port());
                "pong"
            }
        }),
    );
    let server = TestServer::from_builder(app).await.expect("start server");

    // Execute multiple sequential requests using the shared keep-alive client
    for _ in 0..10 {
        let resp = server.get("/ping").await.expect("ping succeeds");
        resp.assert_status(StatusCode::OK)
            .assert_text_equals("pong");
    }

    assert_eq!(
        peer_ports.lock().expect("ports lock").len(),
        1,
        "keep-alive must reuse a single TCP connection across requests"
    );
    server.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn test_chunked_response_streaming() {
    use tokio::sync::Notify;

    let release = Arc::new(Notify::new());
    let handler_release = Arc::clone(&release);
    let app = Rume::new().route(
        "/stream",
        get(move || {
            let release = Arc::clone(&handler_release);
            async move {
                let stream = stream::unfold(0u8, move |i| {
                    let release = Arc::clone(&release);
                    async move {
                        match i {
                            0 => Some((Ok::<_, std::io::Error>("chunk1,"), 1)),
                            1 => {
                                release.notified().await;
                                Some((Ok("chunk2"), 2))
                            }
                            _ => None,
                        }
                    }
                });
                Body::from_stream(stream).into_response()
            }
        }),
    );

    let server = TestServer::from_builder(app).await.expect("start server");

    let mut resp = server
        .client()
        .get(server.url("/stream"))
        .send()
        .await
        .expect("stream request");
    assert_eq!(resp.status(), StatusCode::OK);

    // The first chunk must arrive while the second is still gated; a buffered
    // body would only complete after the release and time out here.
    let first = tokio::time::timeout(Duration::from_secs(2), resp.chunk())
        .await
        .expect("first chunk must not be buffered until the stream ends")
        .expect("chunk read")
        .expect("first chunk");
    assert_eq!(&first[..], b"chunk1,");

    release.notify_one();
    let rest = resp.text().await.expect("remaining body");
    assert_eq!(rest, "chunk2");

    server.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn test_large_request_and_response_bodies() {
    let app = Rume::new().route(
        "/echo-bytes",
        post(|body: axum::body::Bytes| async move { body }),
    );

    let server = TestServer::from_builder(app).await.expect("start server");

    // 2 megabytes of test bytes
    let payload = vec![0xABu8; 2 * 1024 * 1024];

    let req = Request::builder()
        .method(Method::POST)
        .uri("/echo-bytes")
        .header("content-type", "application/octet-stream")
        .body(Body::from(payload.clone()))
        .expect("build request");

    let resp = server.request(req).await.expect("post large body succeeds");
    let resp = resp.assert_status(StatusCode::OK);
    assert_eq!(resp.bytes(), payload.as_slice());

    server.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn test_client_disconnect_during_response_streaming() {
    struct StreamDropGuard(Arc<tokio::sync::Notify>);
    impl Drop for StreamDropGuard {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    let stream_dropped = Arc::new(tokio::sync::Notify::new());
    let stream_dropped_clone = Arc::clone(&stream_dropped);

    let app = Rume::new()
        .route(
            "/slow-stream",
            get(move || {
                let notify = Arc::clone(&stream_dropped_clone);
                async move {
                    let guard = StreamDropGuard(notify);
                    let stream = stream::unfold((false, guard), |(sent_first, guard)| async move {
                        if !sent_first {
                            return Some((
                                Ok::<_, std::io::Error>("data-0\n".to_string()),
                                (true, guard),
                            ));
                        }
                        // Why: stay pending forever while holding `guard` so normal stream
                        // exhaustion can never drop `guard`; only client disconnect / server
                        // cancellation can trigger `stream_dropped`.
                        std::future::pending::<()>().await;
                        drop(guard);
                        None
                    });
                    Body::from_stream(stream).into_response()
                }
            }),
        )
        .route("/health", get(|| async { "healthy" }));

    let server = TestServer::from_builder(app).await.expect("start server");

    // Open a raw TCP socket and read only the first chunk, then drop the socket
    {
        let mut raw = server.connect_raw().await.expect("connect raw socket");
        raw.write_all(b"GET /slow-stream HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write request");

        let mut buf = [0u8; 256];
        let mut received = String::new();
        while !received.contains("data-0") {
            let n = raw.read(&mut buf).await.expect("read initial chunk");
            assert!(n > 0, "stream closed before delivering initial body chunk");
            received.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        // Abruptly drop socket to simulate client disconnect
        drop(raw);
    }

    // Deterministically observe server-side stream cancellation instead of sleeping.
    tokio::time::timeout(Duration::from_secs(2), stream_dropped.notified())
        .await
        .expect("server must cancel and drop the response stream after client disconnect");

    // Server remains completely healthy and handles subsequent traffic
    let health = server.get("/health").await.expect("health succeeds");
    health
        .assert_status(StatusCode::OK)
        .assert_text_equals("healthy");

    server.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn test_graceful_shutdown_with_active_in_flight_requests() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_clone = Arc::clone(&entered);
    let app = Rume::new().route(
        "/slow-work",
        get(move || {
            let entered = Arc::clone(&entered_clone);
            async move {
                entered.notify_one();
                // Intentional slow handler: the request must stay in flight
                // while shutdown drains, so the delay is the behavior under test.
                tokio::time::sleep(Duration::from_millis(50)).await;
                "work-completed"
            }
        }),
    );

    let server = TestServer::from_builder(app).await.expect("start server");

    let client = server.client().clone();
    let url = server.url("/slow-work");

    // Start in-flight request
    let request_task = tokio::spawn(async move { client.get(&url).send().await });

    // Wait until the handler has actively started executing
    entered.notified().await;

    // Trigger graceful shutdown while the request is still executing
    server.shutdown().await.expect("shutdown initiated");

    // Verify the in-flight request completed successfully before termination
    let resp = request_task
        .await
        .expect("task joins")
        .expect("request finishes");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.text().await.unwrap(), "work-completed");
}

#[tokio::test]
async fn test_server_lifecycle_retains_modules_until_explicit_shutdown() {
    use rume::module::{BoxFuture, Module, ModuleContext, ModuleHookResult};
    use std::sync::Mutex;

    struct LifecycleModule {
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Module for LifecycleModule {
        fn name(&self) -> &str {
            "lifecycle-test"
        }

        fn on_start<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ModuleHookResult> {
            let events = Arc::clone(&self.events);
            Box::pin(async move {
                events.lock().unwrap().push("start");
                Ok(())
            })
        }

        fn on_shutdown<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ()> {
            let events = Arc::clone(&self.events);
            Box::pin(async move {
                events.lock().unwrap().push("shutdown");
            })
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let module = LifecycleModule {
        events: Arc::clone(&events),
    };

    let app = Rume::new()
        .register_module(module)
        .route("/ping", get(|| async { "pong" }));

    let server = TestServer::from_builder(app).await.expect("start server");

    // 1. Startup hooks executed, shutdown hooks have NOT executed
    assert_eq!(*events.lock().unwrap(), vec!["start"]);

    // 2. Server handles traffic while module lifecycle is active
    let resp = server.get("/ping").await.expect("request ping");
    resp.assert_status(StatusCode::OK)
        .assert_text_equals("pong");

    // Module must still be active and not shut down
    assert_eq!(*events.lock().unwrap(), vec!["start"]);

    // 3. Explicit graceful shutdown triggers module on_shutdown
    server.shutdown().await.expect("shutdown completes");
    assert_eq!(*events.lock().unwrap(), vec!["start", "shutdown"]);
}

#[tokio::test]
async fn test_server_lifecycle_drop_triggers_cleanup() {
    use rume::module::{BoxFuture, Module, ModuleContext, ModuleHookResult};
    use std::sync::Mutex;

    struct DropLifecycleModule {
        events: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Module for DropLifecycleModule {
        fn name(&self) -> &str {
            "drop-lifecycle"
        }

        fn on_start<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ModuleHookResult> {
            let events = Arc::clone(&self.events);
            Box::pin(async move {
                events.lock().unwrap().push("start");
                Ok(())
            })
        }

        fn on_shutdown<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ()> {
            let events = Arc::clone(&self.events);
            Box::pin(async move {
                events.lock().unwrap().push("shutdown");
            })
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let module = DropLifecycleModule {
        events: Arc::clone(&events),
    };

    let app = Rume::new().register_module(module);
    let server = TestServer::from_builder(app).await.expect("start server");

    assert_eq!(*events.lock().unwrap(), vec!["start"]);

    // Dropping server without awaiting explicit shutdown still guarantees cleanup execution
    drop(server);

    assert_eq!(*events.lock().unwrap(), vec!["start", "shutdown"]);
}
