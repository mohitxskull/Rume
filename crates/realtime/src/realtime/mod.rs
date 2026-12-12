//! Real-time WebSocket and SSE transport for Rume.

pub mod auth;
pub mod hub;
pub mod sse;
pub mod ws;

pub use auth::{
    InMemoryTicketNonceStore, MAX_SOCKET_ID_LEN, RealtimeAuth, RealtimeAuthSource, RealtimeTicket,
    RealtimeTicketSigner, SOCKET_ID_HEADER, SOCKET_ID_QUERY_PARAM, SocketId, TicketNonceStore,
    redact_ticket_query,
};
pub use hub::{
    RealtimeConfig, RealtimeControl, RealtimeError, RealtimeEvent, RealtimeHub, RealtimeRecv,
};
pub use sse::sse_handler;
pub use ws::ws_handler;

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Extension;
    use axum::Router;
    use axum::routing::get;
    use rume_messaging::pubsub::InMemoryPubSub;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::broadcast::presence::{PresenceConnections, PresenceMembership};
    use crate::broadcast::registry::{BroadcastAuthContext, ChannelAuthorization, ChannelRegistry};

    const TEST_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

    fn build_test_router(hub: RealtimeHub, signer: RealtimeTicketSigner) -> Router {
        build_test_router_with_presence(hub, signer, None)
    }

    fn build_test_router_with_presence(
        hub: RealtimeHub,
        signer: RealtimeTicketSigner,
        presence: Option<Arc<PresenceConnections>>,
    ) -> Router {
        let router = Router::new()
            .route("/ws/{room}", get(ws_handler))
            .route("/sse/{room}", get(sse_handler))
            .layer(Extension(hub))
            .layer(Extension(signer));
        match presence {
            Some(connections) => router.layer(Extension(connections)),
            None => router,
        }
    }

    fn build_test_router_with_registry(
        hub: RealtimeHub,
        signer: RealtimeTicketSigner,
        registry: ChannelRegistry<BroadcastAuthContext>,
    ) -> Router {
        build_test_router(hub, signer).layer(Extension(Arc::new(registry)))
    }

    async fn inject_session(
        mut req: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        req.extensions_mut().insert(
            rume_security::auth::Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-0001",
                "session-user",
                60,
            )
            .with_tenant_id("tenant-session"),
        );
        next.run(req).await
    }

    fn build_session_router(hub: RealtimeHub, signer: RealtimeTicketSigner) -> Router {
        Router::new()
            .route("/ws/{room}", get(ws_handler))
            .route("/sse/{room}", get(sse_handler))
            .layer(axum::middleware::from_fn(inject_session))
            .layer(Extension(hub))
            .layer(Extension(signer))
    }

    async fn spawn_test_server(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (addr, handle)
    }

    #[derive(Debug, PartialEq, Eq)]
    enum WsFrame {
        Text(String),
        Close,
        Ping(Vec<u8>),
        Pong(Vec<u8>),
    }

    struct TestWsClient {
        stream: BufReader<TcpStream>,
    }

    impl TestWsClient {
        async fn connect(addr: SocketAddr, path_and_query: &str) -> Result<Self, u16> {
            Self::connect_with_headers(addr, path_and_query, &[]).await
        }

        async fn connect_with_headers(
            addr: SocketAddr,
            path_and_query: &str,
            extra_headers: &[(&str, &str)],
        ) -> Result<Self, u16> {
            let mut stream = TcpStream::connect(addr).await.expect("connect tcp");
            // RFC 6455 §1.3 example key and its deterministic Sec-WebSocket-Accept.
            let key = "dGhlIHNhbXBsZSBub25jZQ==";
            let expected_accept = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
            let mut extra = String::new();
            for (name, value) in extra_headers {
                extra.push_str(&format!("{name}: {value}\r\n"));
            }
            let req = format!(
                "GET {path_and_query} HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: {key}\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 {extra}\r\n"
            );
            stream
                .write_all(req.as_bytes())
                .await
                .expect("write upgrade");

            let mut reader = BufReader::new(stream);
            let mut status_line = String::new();
            reader
                .read_line(&mut status_line)
                .await
                .expect("read status line");
            let code: u16 = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(500);

            let mut accept_ok = false;

            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.expect("read header");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                    && v.trim() == expected_accept
                {
                    accept_ok = true;
                }
            }

            if code == 101 && accept_ok {
                Ok(Self { stream: reader })
            } else {
                Err(code)
            }
        }

        async fn read_frame(&mut self) -> Option<WsFrame> {
            let mut hdr = [0u8; 2];
            if self.stream.read_exact(&mut hdr).await.is_err() {
                return None;
            }
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let len_code = hdr[1] & 0x7f;
            let len: usize = match len_code {
                126 => {
                    let mut b = [0u8; 2];
                    self.stream.read_exact(&mut b).await.ok()?;
                    u16::from_be_bytes(b) as usize
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.stream.read_exact(&mut b).await.ok()?;
                    u64::from_be_bytes(b) as usize
                }
                n => n as usize,
            };
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m).await.ok()?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            if len > 0 {
                self.stream.read_exact(&mut payload).await.ok()?;
            }
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            match opcode {
                0x1 => Some(WsFrame::Text(
                    String::from_utf8_lossy(&payload).into_owned(),
                )),
                0x8 => Some(WsFrame::Close),
                0x9 => Some(WsFrame::Ping(payload)),
                0xA => Some(WsFrame::Pong(payload)),
                _ => None,
            }
        }

        async fn send_pong(&mut self, payload: &[u8]) {
            // RFC 6455 client-to-server masked Pong frame (FIN=1, opcode=0xA).
            let mask = [0x12, 0x34, 0x56, 0x78];
            let mut frame = Vec::with_capacity(2 + 4 + payload.len());
            frame.push(0x8A);
            frame.push(0x80 | (payload.len() as u8));
            frame.extend_from_slice(&mask);
            for (i, b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i % 4]);
            }
            self.stream
                .get_mut()
                .write_all(&frame)
                .await
                .expect("write pong frame");
            self.stream.get_mut().flush().await.expect("flush pong");
        }
    }

    #[tokio::test]
    async fn ws_and_sse_receive_tenant_scoped_broadcasts_and_isolate_tenants() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket_a = signer
            .issue("user-a", "tenant-a", None, 60)
            .expect("ticket a");
        let ticket_b = signer
            .issue("user-b", "tenant-b", None, 60)
            .expect("ticket b");

        let (addr, server) = spawn_test_server(build_test_router(hub.clone(), signer)).await;

        let mut ws_a = TestWsClient::connect(addr, &format!("/ws/lobby?ticket={ticket_a}"))
            .await
            .expect("ws tenant-a connect");
        let mut ws_b = TestWsClient::connect(addr, &format!("/ws/lobby?ticket={ticket_b}"))
            .await
            .expect("ws tenant-b connect");

        let client = reqwest::Client::new();
        let mut sse_a = client
            .get(format!("http://{addr}/sse/lobby?ticket={ticket_a}"))
            .send()
            .await
            .expect("sse tenant-a");
        assert_eq!(sse_a.status(), reqwest::StatusCode::OK);

        // Republish until both transports observe the event: receiving it is
        // the proof that their subscriptions registered, so no sleep is needed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut ws_a_text = String::new();
        let mut sse_body = String::new();
        while ws_a_text.is_empty() || !sse_body.contains("hello-a") {
            hub.publish(
                "tenant-a",
                "lobby",
                RealtimeEvent::new("chat", serde_json::json!({"msg": "hello-a"})),
            )
            .await
            .expect("publish tenant-a");

            if ws_a_text.is_empty()
                && let Ok(Some(WsFrame::Text(txt))) =
                    tokio::time::timeout(Duration::from_millis(100), ws_a.read_frame()).await
            {
                ws_a_text.push_str(&txt);
            }
            if !sse_body.contains("hello-a")
                && let Ok(Ok(Some(chunk))) =
                    tokio::time::timeout(Duration::from_millis(100), sse_a.chunk()).await
            {
                sse_body.push_str(&String::from_utf8_lossy(&chunk));
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "WS/SSE subscriptions never registered"
            );
        }
        assert!(
            ws_a_text.contains("hello-a"),
            "unexpected ws_a text: {ws_a_text}"
        );
        assert!(
            sse_body.contains("hello-a"),
            "unexpected sse_a body: {sse_body}"
        );

        // WS tenant-b must NOT receive tenant-a's broadcast.
        let no_cross = tokio::time::timeout(Duration::from_millis(80), ws_b.read_frame()).await;
        assert!(
            no_cross.is_err(),
            "tenant-b must not receive tenant-a broadcast"
        );

        server.abort();
    }

    #[tokio::test]
    async fn ws_skips_events_excluded_for_its_socket_id() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub.clone(), signer)).await;

        let mut excluded =
            TestWsClient::connect(addr, &format!("/ws/lobby?ticket={ticket}&socket_id=tab-a"))
                .await
                .expect("excluded ws connect");
        let mut other =
            TestWsClient::connect(addr, &format!("/ws/lobby?ticket={ticket}&socket_id=tab-b"))
                .await
                .expect("other ws connect");

        hub.publish(
            "acme",
            "lobby",
            RealtimeEvent::new("chat", serde_json::json!({"msg": "hello"})).except_socket("tab-a"),
        )
        .await
        .expect("publish");

        let frame = tokio::time::timeout(Duration::from_secs(2), other.read_frame())
            .await
            .expect("other ws timeout")
            .expect("other ws frame");
        match frame {
            WsFrame::Text(txt) => assert!(txt.contains("hello"), "unexpected text: {txt}"),
            other => panic!("expected Text frame, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), excluded.read_frame())
                .await
                .is_err(),
            "the excluded socket must not receive the event"
        );

        server.abort();
    }

    #[tokio::test]
    async fn sse_skips_events_excluded_for_its_socket_id() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub.clone(), signer)).await;
        let client = reqwest::Client::new();

        let mut excluded = client
            .get(format!(
                "http://{addr}/sse/lobby?ticket={ticket}&socket_id=tab-a"
            ))
            .send()
            .await
            .expect("excluded sse");
        let mut other = client
            .get(format!(
                "http://{addr}/sse/lobby?ticket={ticket}&socket_id=tab-b"
            ))
            .send()
            .await
            .expect("other sse");
        assert_eq!(other.status(), reqwest::StatusCode::OK);

        hub.publish(
            "acme",
            "lobby",
            RealtimeEvent::new("chat", serde_json::json!({"msg": "hello"})).except_socket("tab-a"),
        )
        .await
        .expect("publish");

        let chunk = tokio::time::timeout(Duration::from_secs(2), other.chunk())
            .await
            .expect("other sse timeout")
            .expect("other sse chunk ok")
            .expect("other sse chunk some");
        assert!(
            String::from_utf8_lossy(&chunk).contains("hello"),
            "the non-excluded SSE client must receive the event"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), excluded.chunk())
                .await
                .is_err(),
            "the excluded SSE client must not receive the event"
        );

        server.abort();
    }

    #[tokio::test]
    async fn ws_disconnect_releases_presence_connections() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer
            .issue_with_socket_id("user-1", "acme", None, Some("tab-ws".into()), 60)
            .expect("ticket");
        let (connections, mut receiver) = PresenceConnections::new(8);
        let membership = PresenceMembership::new("acme", "presence-teams.7", "user-1");
        connections.register("tab-ws", membership.clone());

        let (addr, server) = spawn_test_server(build_test_router_with_presence(
            hub,
            signer,
            Some(Arc::clone(&connections)),
        ))
        .await;

        let ws =
            TestWsClient::connect(addr, &format!("/ws/lobby?ticket={ticket}&socket_id=tab-ws"))
                .await
                .expect("ws connect");
        drop(ws);

        let released = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("ws disconnect release timeout")
            .expect("ws disconnect release");
        assert_eq!(released, membership);
        assert_eq!(connections.connection_count(&membership), 0);

        server.abort();
    }

    #[tokio::test]
    async fn ws_rejects_private_room_without_channel_registry_or_scoped_ticket() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let status =
            match TestWsClient::connect(addr, &format!("/ws/private-orders.42?ticket={ticket}"))
                .await
            {
                Err(status) => status,
                Ok(_) => panic!("unscoped ticket must not join a private room"),
            };
        assert_eq!(status, 403);

        server.abort();
    }

    #[tokio::test]
    async fn ws_rejects_presence_room_with_unscoped_ticket() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let status =
            match TestWsClient::connect(addr, &format!("/ws/presence-teams.7?ticket={ticket}"))
                .await
            {
                Err(status) => status,
                Ok(_) => panic!("unscoped ticket must not join a presence room"),
            };
        assert_eq!(status, 403);

        server.abort();
    }

    #[tokio::test]
    async fn sse_rejects_private_and_presence_rooms_without_authorization() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;
        let client = reqwest::Client::new();

        for room in ["private-orders.42", "presence-teams.7"] {
            let response = client
                .get(format!("http://{addr}/sse/{room}?ticket={ticket}"))
                .send()
                .await
                .expect("sse request");
            assert_eq!(
                response.status(),
                reqwest::StatusCode::FORBIDDEN,
                "SSE must reject unprotected {room}"
            );
        }

        server.abort();
    }

    #[tokio::test]
    async fn ws_and_sse_allow_private_room_with_matching_scoped_ticket_or_registry_approval() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let scoped = signer
            .issue("user-1", "acme", Some("private-orders.42".into()), 60)
            .expect("scoped ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer.clone())).await;
        let client = reqwest::Client::new();

        let ws = TestWsClient::connect(addr, &format!("/ws/private-orders.42?ticket={scoped}"))
            .await
            .expect("scoped ticket joins its room");
        drop(ws);
        let sse = client
            .get(format!(
                "http://{addr}/sse/private-orders.42?ticket={scoped}"
            ))
            .send()
            .await
            .expect("sse request");
        assert_eq!(sse.status(), reqwest::StatusCode::OK);
        server.abort();

        // Registry approval also authorizes an otherwise unscoped identity.
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let unscoped = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let registry = ChannelRegistry::new()
            .private(
                "orders.{order}",
                |params, _ctx: BroadcastAuthContext| async move {
                    if params.get("order") == Some("42") {
                        ChannelAuthorization::Allowed
                    } else {
                        ChannelAuthorization::Denied
                    }
                },
            )
            .expect("private pattern");
        let (addr, server) =
            spawn_test_server(build_test_router_with_registry(hub, signer, registry)).await;
        let ws = TestWsClient::connect(addr, &format!("/ws/private-orders.42?ticket={unscoped}"))
            .await
            .expect("registry approval joins the room");
        drop(ws);
        server.abort();
    }

    #[tokio::test]
    async fn ws_rejects_scoped_ticket_for_different_room() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer
            .issue("user-1", "acme", Some("private-orders.42".into()), 60)
            .expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let status =
            match TestWsClient::connect(addr, &format!("/ws/private-orders.99?ticket={ticket}"))
                .await
            {
                Err(status) => status,
                Ok(_) => panic!("a room-scoped ticket must not join another room"),
            };
        assert_eq!(status, 403);

        server.abort();
    }

    #[tokio::test]
    async fn rejects_malformed_socket_ids() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let too_long = "a".repeat(MAX_SOCKET_ID_LEN + 1);
        let result = TestWsClient::connect(
            addr,
            &format!("/ws/lobby?ticket={ticket}&socket_id={too_long}"),
        )
        .await;
        assert!(
            matches!(result, Err(400)),
            "oversized socket id must be rejected"
        );

        server.abort();
    }

    #[tokio::test]
    async fn realtime_hub_with_pubsub_deduplicates_origin_node_id() {
        let pubsub = Arc::new(InMemoryPubSub::new());
        let hub1 = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(pubsub.clone());
        let hub2 = RealtimeHub::new(RealtimeConfig::default()).with_pubsub(pubsub);

        assert_ne!(hub1.node_id(), hub2.node_id());

        let mut sub1 = hub1.subscribe("acme", "updates").await.expect("sub1");
        let mut sub2 = hub2.subscribe("acme", "updates").await.expect("sub2");

        hub1.publish(
            "acme",
            "updates",
            RealtimeEvent::new("tick", serde_json::json!({"n": 1})),
        )
        .await
        .expect("publish");

        // hub1 receives exactly once (from local broadcast, NOT echoed back from pubsub).
        let ev1 = tokio::time::timeout(Duration::from_secs(1), sub1.recv())
            .await
            .expect("sub1 timeout");
        assert!(matches!(ev1, RealtimeRecv::Event(ref e) if e.event == "tick"));
        let dup1 = tokio::time::timeout(Duration::from_millis(80), sub1.recv()).await;
        assert!(
            dup1.is_err(),
            "hub1 must deduplicate its own origin_node_id"
        );

        // hub2 receives the event once via PubSub backplane.
        let ev2 = tokio::time::timeout(Duration::from_secs(1), sub2.recv())
            .await
            .expect("sub2 timeout");
        assert!(matches!(ev2, RealtimeRecv::Event(ref e) if e.event == "tick"));
    }

    #[tokio::test]
    async fn ws_heartbeat_timeout_closes_unresponsive_client() {
        let cfg = RealtimeConfig::default()
            .with_heartbeat_interval(Duration::from_millis(25))
            .with_heartbeat_timeout(Duration::from_millis(50));
        let hub = RealtimeHub::new(cfg);
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");

        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;
        let mut ws = TestWsClient::connect(addr, &format!("/ws/hb?ticket={ticket}"))
            .await
            .expect("ws connect");

        // Read frames without sending Pong; server should send Ping then Close (or EOF).
        let mut saw_close = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), ws.read_frame()).await {
                Ok(Some(WsFrame::Ping(_))) => {
                    // Intentionally do NOT reply with Pong.
                }
                Ok(Some(WsFrame::Close)) | Ok(None) => {
                    saw_close = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(_) => break,
            }
        }
        assert!(
            saw_close,
            "unresponsive client must be closed after heartbeat_timeout"
        );
        server.abort();
    }

    #[tokio::test]
    async fn realtime_graceful_shutdown_sends_ws_close_and_sse_reconnect() {
        let cfg = RealtimeConfig::default().with_shutdown_drain_timeout(Duration::from_secs(2));
        let hub = RealtimeHub::new(cfg);
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");

        let (addr, server) = spawn_test_server(build_test_router(hub.clone(), signer)).await;
        let mut ws = TestWsClient::connect(addr, &format!("/ws/drain?ticket={ticket}"))
            .await
            .expect("ws connect");

        let client = reqwest::Client::new();
        let mut sse = client
            .get(format!("http://{addr}/sse/drain?ticket={ticket}"))
            .send()
            .await
            .expect("sse connect");
        assert_eq!(sse.status(), reqwest::StatusCode::OK);

        // Warm-up round trip proves both transports have registered their
        // subscriptions before shutdown; no sleep needed.
        hub.publish(
            "acme",
            "drain",
            RealtimeEvent::new("warmup", serde_json::json!({})),
        )
        .await
        .expect("warmup publish");
        let warm = tokio::time::timeout(Duration::from_secs(2), ws.read_frame())
            .await
            .expect("ws warmup timeout")
            .expect("ws warmup frame");
        assert!(matches!(warm, WsFrame::Text(ref txt) if txt.contains("warmup")));
        let mut sse_warm = String::new();
        while !sse_warm.contains("warmup") {
            let chunk = tokio::time::timeout(Duration::from_secs(2), sse.chunk())
                .await
                .expect("sse warmup timeout")
                .expect("sse warmup chunk")
                .expect("sse warmup body");
            sse_warm.push_str(&String::from_utf8_lossy(&chunk));
        }
        hub.shutdown().await;

        let frame = tokio::time::timeout(Duration::from_secs(2), ws.read_frame())
            .await
            .expect("ws close timeout");
        assert_eq!(
            frame,
            Some(WsFrame::Close),
            "WS must receive Close frame on shutdown"
        );

        let mut sse_text = String::new();
        while let Ok(Ok(Some(bytes))) =
            tokio::time::timeout(Duration::from_secs(1), sse.chunk()).await
        {
            sse_text.push_str(&String::from_utf8_lossy(&bytes));
            if sse_text.contains("reconnect") {
                break;
            }
        }
        assert!(
            sse_text.contains("event: reconnect"),
            "SSE must emit event: reconnect on shutdown, got: {sse_text}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn realtime_auth_rejects_missing_or_cross_tenant_ticket() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let tenant_a_ticket = signer
            .issue("user-1", "tenant-a", None, 60)
            .expect("ticket");
        let room_a_ticket = signer
            .issue("user-1", "tenant-a", Some("room-a".to_string()), 60)
            .expect("room ticket");

        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;
        let client = reqwest::Client::new();

        // Missing ticket -> 401 Unauthorized.
        let missing = client
            .get(format!("http://{addr}/sse/room-a"))
            .send()
            .await
            .expect("missing ticket req");
        assert_eq!(missing.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Cross-tenant query parameter mismatch -> 403 Forbidden.
        let cross_tenant = client
            .get(format!(
                "http://{addr}/sse/room-a?ticket={tenant_a_ticket}&tenant_id=tenant-b"
            ))
            .send()
            .await
            .expect("cross tenant req");
        assert_eq!(cross_tenant.status(), reqwest::StatusCode::FORBIDDEN);

        // Room-scoped ticket targeting another room -> 403 Forbidden.
        let wrong_room = client
            .get(format!("http://{addr}/sse/room-b?ticket={room_a_ticket}"))
            .send()
            .await
            .expect("wrong room req");
        assert_eq!(wrong_room.status(), reqwest::StatusCode::FORBIDDEN);

        // Redaction helper masks ticket query parameter.
        let redacted = redact_ticket_query(&format!("/ws/room-a?ticket={tenant_a_ticket}&foo=bar"));
        assert!(!redacted.contains(&tenant_a_ticket));
        assert!(redacted.contains("ticket=[REDACTED]"));

        server.abort();
    }

    #[tokio::test]
    async fn realtime_hub_rejects_colon_identifiers_and_surfaces_lagged() {
        let hub = RealtimeHub::new(RealtimeConfig::default().with_channel_capacity(2));

        let bad_tenant = hub
            .publish(
                "bad:tenant",
                "room",
                RealtimeEvent::new("ev", serde_json::json!(1)),
            )
            .await;
        assert!(matches!(
            bad_tenant,
            Err(RealtimeError::InvalidIdentifier {
                kind: "tenant_id",
                ..
            })
        ));

        let bad_room = hub.subscribe("acme", "bad:room").await;
        assert!(matches!(
            bad_room,
            Err(RealtimeError::InvalidIdentifier { kind: "room", .. })
        ));

        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        assert!(matches!(
            signer.issue("user-1", "acme\nbad", None, 60),
            Err(RealtimeError::InvalidIdentifier {
                kind: "tenant_id",
                ..
            })
        ));
        assert!(matches!(
            signer.issue("user-1", "acme", Some("room\x00bad".to_string()), 60),
            Err(RealtimeError::InvalidIdentifier { kind: "room", .. })
        ));
        assert!(matches!(
            signer.issue("user-1", "", None, 60),
            Err(RealtimeError::InvalidIdentifier {
                kind: "tenant_id",
                ..
            })
        ));
        assert!(matches!(
            signer.issue("user-1", "acme", Some("a:b".to_string()), 60),
            Err(RealtimeError::InvalidIdentifier { kind: "room", .. })
        ));

        let mut sub = hub.subscribe("acme", "fast").await.expect("subscribe");
        for i in 0..5 {
            hub.publish(
                "acme",
                "fast",
                RealtimeEvent::new("n", serde_json::json!(i)),
            )
            .await
            .expect("publish");
        }
        assert!(matches!(sub.recv().await, RealtimeRecv::Lagged(_)));
    }

    #[tokio::test]
    async fn realtime_auth_accepts_auth_user_and_session_from_extensions() {
        use axum::extract::FromRequestParts;
        use rume_security::auth::{AuthUser, Session};

        let mut req_user = axum::http::Request::builder()
            .uri("/ws/room")
            .body(())
            .unwrap();
        req_user
            .extensions_mut()
            .insert(AuthUser::new("u1").with_tenant_id("t1"));
        let (mut parts, _) = req_user.into_parts();
        let auth = RealtimeAuth::from_request_parts(&mut parts, &())
            .await
            .expect("AuthUser with tenant_id should authenticate");
        assert_eq!(auth.subject, "u1");
        assert_eq!(auth.tenant_id, "t1");

        let mut req_session = axum::http::Request::builder()
            .uri("/sse/room")
            .body(())
            .unwrap();
        req_session.extensions_mut().insert(
            Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-0001",
                "u2",
                60,
            )
            .with_tenant_id("t2"),
        );
        let (mut parts_s, _) = req_session.into_parts();
        let auth_s = RealtimeAuth::from_request_parts(&mut parts_s, &())
            .await
            .expect("Session with tenant_id should authenticate");
        assert_eq!(auth_s.subject, "u2");
        assert_eq!(auth_s.tenant_id, "t2");
    }

    #[tokio::test]
    async fn ws_high_rate_broadcast_does_not_starve_pong_heartbeat() {
        let hub = RealtimeHub::new(
            RealtimeConfig::default()
                .with_channel_capacity(512)
                .with_heartbeat_interval(Duration::from_millis(40))
                .with_heartbeat_timeout(Duration::from_millis(120)),
        );
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer
            .issue("user-fast", "tenant-fast", None, 60)
            .expect("ticket");

        let (addr, server) = spawn_test_server(build_test_router(hub.clone(), signer)).await;
        let mut ws = TestWsClient::connect(addr, &format!("/ws/firehose?ticket={ticket}"))
            .await
            .expect("ws connect");

        let pub_hub = hub.clone();
        let publisher = tokio::spawn(async move {
            let mut seq = 0u64;
            loop {
                seq += 1;
                let _ = pub_hub
                    .publish(
                        "tenant-fast",
                        "firehose",
                        RealtimeEvent::new("tick", serde_json::json!({ "seq": seq })),
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });

        let mut pongs_sent = 0usize;
        let mut texts_received = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

        while pongs_sent < 3 {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for 3 heartbeat ping/pong cycles (pongs_sent={pongs_sent}, texts={texts_received})"
            );
            let frame = tokio::time::timeout(remaining, ws.read_frame())
                .await
                .expect("ws read timeout")
                .expect("ws must not close during active ping/pong");
            match frame {
                WsFrame::Ping(payload) => {
                    ws.send_pong(&payload).await;
                    pongs_sent += 1;
                }
                WsFrame::Text(_) => {
                    texts_received += 1;
                }
                WsFrame::Close => {
                    panic!(
                        "unexpected Close frame during high-rate broadcast with timely Pongs (pongs_sent={pongs_sent}, texts={texts_received})"
                    );
                }
                WsFrame::Pong(_) => {}
            }
        }

        assert!(texts_received > 0, "expected broadcast text frames");
        publisher.abort();
        server.abort();
    }

    #[tokio::test]
    async fn cross_origin_ws_cookie_session_upgrade_is_forbidden() {
        let hub = RealtimeHub::new(
            RealtimeConfig::default().with_allowed_origins(["https://app.example.com"]),
        );
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let (addr, server) = spawn_test_server(build_session_router(hub, signer)).await;

        let cross_origin = TestWsClient::connect_with_headers(
            addr,
            "/ws/lobby",
            &[
                ("Cookie", "session=abc123"),
                ("Origin", "https://evil.example.com"),
            ],
        )
        .await;
        assert_eq!(
            cross_origin.err(),
            Some(403),
            "cross-origin cookie upgrade must be forbidden"
        );

        let missing_origin =
            TestWsClient::connect_with_headers(addr, "/ws/lobby", &[("Cookie", "session=abc123")])
                .await;
        assert_eq!(
            missing_origin.err(),
            Some(403),
            "cookie upgrade without Origin must fail closed"
        );

        let cross_site = TestWsClient::connect_with_headers(
            addr,
            "/ws/lobby",
            &[
                ("Cookie", "session=abc123"),
                ("Origin", "https://app.example.com"),
                ("Sec-Fetch-Site", "cross-site"),
            ],
        )
        .await;
        assert_eq!(
            cross_site.err(),
            Some(403),
            "Sec-Fetch-Site: cross-site must be rejected"
        );

        let allowed = TestWsClient::connect_with_headers(
            addr,
            "/ws/lobby",
            &[
                ("Cookie", "session=abc123"),
                ("Origin", "https://app.example.com"),
                ("Sec-Fetch-Site", "same-origin"),
            ],
        )
        .await;
        assert!(
            allowed.is_ok(),
            "same-origin cookie upgrade from an allowed origin must succeed"
        );

        server.abort();
    }

    #[tokio::test]
    async fn expired_ticket_closes_active_ws_connection() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 2).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let mut ws = TestWsClient::connect(addr, &format!("/ws/expiring?ticket={ticket}"))
            .await
            .expect("ws connect");

        let frame = tokio::time::timeout(Duration::from_secs(5), ws.read_frame())
            .await
            .expect("expired connection must close, not hang")
            .expect("close frame expected");
        assert_eq!(frame, WsFrame::Close);

        server.abort();
    }

    #[tokio::test]
    async fn expired_ticket_ends_active_sse_connection() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 2).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;
        let client = reqwest::Client::new();

        let mut sse = client
            .get(format!("http://{addr}/sse/expiring?ticket={ticket}"))
            .send()
            .await
            .expect("sse connect");
        assert_eq!(sse.status(), reqwest::StatusCode::OK);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match tokio::time::timeout_at(deadline, sse.chunk())
                .await
                .expect("expired sse stream must end, not hang")
            {
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(err) => panic!("unexpected sse stream error: {err}"),
            }
        }

        server.abort();
    }

    #[tokio::test]
    async fn replayed_ticket_nonce_is_rejected() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET)
            .expect("signer")
            .with_in_memory_ticket_nonce_store();
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let first = TestWsClient::connect(addr, &format!("/ws/once?ticket={ticket}"))
            .await
            .expect("first ticket use succeeds");
        drop(first);

        let replayed = TestWsClient::connect(addr, &format!("/ws/once?ticket={ticket}")).await;
        assert_eq!(
            replayed.err(),
            Some(401),
            "a replayed ticket nonce must be rejected"
        );

        server.abort();
    }

    #[tokio::test]
    async fn duplicate_tenant_id_query_param_is_rejected() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub, signer)).await;

        let duplicate = TestWsClient::connect(
            addr,
            &format!("/ws/lobby?ticket={ticket}&tenant_id=acme&tenant_id=acme"),
        )
        .await;
        assert_eq!(
            duplicate.err(),
            Some(400),
            "duplicate tenant_id query params must be rejected"
        );

        server.abort();
    }

    #[tokio::test]
    async fn disconnect_subject_closes_matching_connection() {
        let hub = RealtimeHub::new(RealtimeConfig::default());
        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let (addr, server) = spawn_test_server(build_test_router(hub.clone(), signer)).await;

        let mut ws = TestWsClient::connect(addr, &format!("/ws/revoke?ticket={ticket}"))
            .await
            .expect("ws connect");
        // Retry instead of sleeping: a signal with zero receivers is a no-op,
        // so repeating it is safe until the upgraded connection subscribes.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let receivers = loop {
            let receivers = hub
                .disconnect_subject("acme", "user-1")
                .expect("disconnect signal");
            if receivers >= 1 {
                break receivers;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "connection never subscribed to controls"
            );
            tokio::task::yield_now().await;
        };
        assert!(receivers >= 1, "connection must be subscribed to controls");

        let frame = tokio::time::timeout(Duration::from_secs(2), ws.read_frame())
            .await
            .expect("revoked connection must close")
            .expect("close frame expected");
        assert_eq!(frame, WsFrame::Close);

        server.abort();
    }

    #[tokio::test]
    async fn wildcard_and_dot_segment_room_names_are_rejected() {
        let hub = RealtimeHub::new(RealtimeConfig::default());

        for room in ["*", "?", ">", "[", "]", ".", "..", "has space", "a\tb"] {
            let result = hub.subscribe("acme", room).await;
            assert!(
                matches!(
                    result,
                    Err(RealtimeError::InvalidIdentifier { kind: "room", .. })
                ),
                "room {room:?} must be rejected"
            );
        }

        // Dots inside legitimate room names stay valid.
        assert!(hub.subscribe("acme", "private-orders.42").await.is_ok());
        assert!(hub.subscribe("acme", "presence-teams.7").await.is_ok());
    }

    #[test]
    fn slow_consumer_is_evicted_after_three_lagged_events() {
        use crate::realtime::hub::LagTracker;

        let mut tracker = LagTracker::new(3);
        assert!(!tracker.record(&RealtimeRecv::Lagged(1)));
        assert!(!tracker.record(&RealtimeRecv::Lagged(2)));
        assert!(tracker.record(&RealtimeRecv::Lagged(3)));

        // A delivered event resets the consecutive-lag count.
        let mut tracker = LagTracker::new(3);
        assert!(!tracker.record(&RealtimeRecv::Lagged(1)));
        assert!(!tracker.record(&RealtimeRecv::Lagged(1)));
        assert!(!tracker.record(&RealtimeRecv::Event(RealtimeEvent::new(
            "ok",
            serde_json::json!({})
        ))));
        assert!(!tracker.record(&RealtimeRecv::Lagged(1)));
        assert!(!tracker.record(&RealtimeRecv::Lagged(1)));
        assert!(tracker.record(&RealtimeRecv::Lagged(1)));
    }

    #[tokio::test]
    async fn sse_event_with_crlf_or_nul_is_rejected_without_panicking() {
        let hub = RealtimeHub::new(RealtimeConfig::default());

        for event in ["line\r\ninjected", "nul\0byte", "bare\nnewline"] {
            let result = hub
                .publish(
                    "acme",
                    "room",
                    RealtimeEvent::new(event, serde_json::json!({})),
                )
                .await;
            assert!(
                matches!(
                    result,
                    Err(RealtimeError::InvalidIdentifier { kind: "event", .. })
                ),
                "event {event:?} must be rejected"
            );
        }

        let bad_id = RealtimeEvent::new("ok", serde_json::json!({})).with_id("bad\0id");
        assert!(matches!(
            bad_id.validate(),
            Err(RealtimeError::InvalidIdentifier {
                kind: "event_id",
                ..
            })
        ));

        // A valid event still builds an SSE event without panicking.
        let valid = RealtimeEvent::new("ok", serde_json::json!({"n": 1})).with_id("id-1");
        assert!(valid.validate().is_ok());
        let _ = axum::response::sse::Event::default()
            .event(valid.event)
            .data(valid.data.to_string());
    }

    #[tokio::test]
    async fn duplicate_authorization_headers_are_rejected() {
        use axum::extract::FromRequestParts;
        use axum::http::header::AUTHORIZATION;

        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let mut req = axum::http::Request::builder()
            .uri("/ws/lobby")
            .header(AUTHORIZATION, "Bearer first")
            .header(AUTHORIZATION, "Bearer second")
            .body(())
            .unwrap();
        req.extensions_mut().insert(signer);
        let (mut parts, _) = req.into_parts();

        let result = RealtimeAuth::from_request_parts(&mut parts, &()).await;
        assert!(
            matches!(result, Err(RealtimeError::Unauthorized(_))),
            "duplicate Authorization headers must be rejected"
        );
    }

    #[tokio::test]
    async fn percent_encoded_ticket_query_param_is_decoded() {
        use axum::extract::FromRequestParts;

        let signer = RealtimeTicketSigner::new(TEST_SECRET).expect("signer");
        let ticket = signer.issue("user-1", "acme", None, 60).expect("ticket");
        let encoded = ticket.replace('.', "%2E");
        let mut req = axum::http::Request::builder()
            .uri(format!("/ws/lobby?ticket={encoded}"))
            .body(())
            .unwrap();
        req.extensions_mut().insert(signer);
        let (mut parts, _) = req.into_parts();

        let auth = RealtimeAuth::from_request_parts(&mut parts, &())
            .await
            .expect("percent-encoded ticket must verify");
        assert_eq!(auth.tenant_id, "acme");
        assert_eq!(auth.subject, "user-1");
    }

    #[test]
    fn realtime_ticket_signer_supports_previous_key_rotation() {
        const OLD_KEY: &[u8] = b"old-key-material-0123456789abcdef";
        const NEW_KEY: &[u8] = b"new-key-material-0123456789abcdef";
        const OTHER_KEY: &[u8] = b"other-key-material-0123456789abc";

        let old = RealtimeTicketSigner::new(OLD_KEY).expect("old signer");
        let ticket = old.issue("user-1", "acme", None, 60).expect("ticket");

        let rotated = RealtimeTicketSigner::new(NEW_KEY)
            .expect("new signer")
            .with_previous_key(OLD_KEY)
            .expect("previous key");
        assert!(
            rotated.verify(&ticket).is_ok(),
            "rotated signer must accept tickets signed with the previous key"
        );

        let unrelated = RealtimeTicketSigner::new(OTHER_KEY).expect("unrelated signer");
        assert!(unrelated.verify(&ticket).is_err());
    }
}
