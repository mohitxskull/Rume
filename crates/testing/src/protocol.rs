//! Protocol-level test helpers (WebSocket and gRPC).

#[cfg(feature = "websocket")]
pub use websocket::TestWebSocket;

#[cfg(feature = "websocket")]
mod websocket {
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::{Error, Message};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

    use crate::server::TestServer;

    /// A connected WebSocket client for TCP integration tests.
    pub struct TestWebSocket {
        stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    }

    impl TestWebSocket {
        /// Connects to `path` on `server` over `ws://`.
        pub async fn connect(server: &TestServer, path: &str) -> Result<Self, Error> {
            let path = if path.starts_with('/') {
                path.to_owned()
            } else {
                format!("/{path}")
            };
            let url = format!("ws://{}{path}", server.local_addr());
            let (stream, _) = connect_async(url).await?;
            Ok(Self { stream })
        }

        /// Sends a text frame.
        pub async fn send_text(&mut self, text: impl Into<String>) -> Result<(), Error> {
            self.stream.send(Message::text(text.into())).await
        }

        /// Receives the next frame.
        pub async fn recv(&mut self) -> Option<Result<Message, Error>> {
            self.stream.next().await
        }

        /// Receives the next text frame, skipping ping/pong control frames.
        pub async fn recv_text(&mut self) -> String {
            loop {
                match self.recv().await {
                    Some(Ok(Message::Text(text))) => return text.as_str().to_owned(),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => {
                        panic!("websocket closed before a text message")
                    }
                    Some(Ok(other)) => panic!("expected a text message, got {other:?}"),
                    Some(Err(err)) => panic!("websocket error: {err}"),
                }
            }
        }

        /// Sends a close frame and drains the peer's acknowledgment.
        pub async fn close(mut self) -> Result<(), Error> {
            self.stream.close(None).await
        }
    }

    #[cfg(test)]
    mod tests {
        use axum::Router;
        use axum::extract::ws::{Message, WebSocketUpgrade};
        use axum::routing::get;

        use super::*;

        #[tokio::test]
        async fn websocket_echo_roundtrip() {
            let router = Router::new().route(
                "/ws",
                get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        while let Some(Ok(Message::Text(text))) = socket.recv().await {
                            let reply = Message::Text(format!("echo:{text}").into());
                            if socket.send(reply).await.is_err() {
                                break;
                            }
                        }
                    })
                }),
            );
            let server = TestServer::start(router).await.expect("start server");
            let mut ws = TestWebSocket::connect(&server, "/ws")
                .await
                .expect("connect websocket");
            ws.send_text("hi").await.expect("send");
            assert_eq!(ws.recv_text().await, "echo:hi");
            ws.close().await.expect("close");
            server.shutdown().await.expect("shutdown");
        }
    }
}

#[cfg(feature = "grpc")]
pub use grpc::tonic_in_memory_duplex;

#[cfg(feature = "grpc")]
mod grpc {
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
    use tonic::transport::server::{Connected, Router};
    use tonic::transport::{Channel, Endpoint};

    /// One half of an in-memory duplex stream.
    struct DuplexIo(DuplexStream);

    impl AsyncRead for DuplexIo {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for DuplexIo {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_flush(cx)
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
        }
    }

    impl Connected for DuplexIo {
        type ConnectInfo = ();

        fn connect_info(&self) {}
    }

    /// Serves `router` over an in-memory duplex pipe and returns a connected channel.
    ///
    /// The returned [`Channel`] speaks to `router` without binding a socket; the
    /// [`tokio::task::JoinHandle`] owns the server and should be aborted or awaited
    /// when the test ends.
    #[allow(clippy::type_complexity)]
    pub async fn tonic_in_memory_duplex<L, ResBody>(
        router: Router<L>,
    ) -> Result<(Channel, tokio::task::JoinHandle<()>), Box<dyn std::error::Error + Send + Sync>>
    where
        L: tower::Layer<tonic::service::Routes> + Send + 'static,
        L::Service: tower::Service<
                tonic::codegen::http::Request<tonic::body::Body>,
                Response = tonic::codegen::http::Response<ResBody>,
            > + Clone
            + Send
            + 'static,
        <L::Service as tower::Service<tonic::codegen::http::Request<tonic::body::Body>>>::Future:
            Send,
        <L::Service as tower::Service<tonic::codegen::http::Request<tonic::body::Body>>>::Error:
            Into<tonic::codegen::StdError> + Send,
        ResBody: tonic::codegen::Body<Data = tonic::codegen::Bytes> + Send + 'static,
        ResBody::Error: Into<tonic::codegen::StdError>,
    {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let incoming =
            tonic::codegen::tokio_stream::once(Ok::<_, std::io::Error>(DuplexIo(server_io)));
        let server = tokio::spawn(async move {
            let _ = router.serve_with_incoming(incoming).await;
        });

        // The connector is only used for the initial connection; keep the single
        // client half in a slot and fail loudly if tonic ever reconnects.
        let client_io = Arc::new(Mutex::new(Some(client_io)));
        let endpoint = Endpoint::try_from("http://[::1]:50051")?;
        let channel = endpoint
            .connect_with_connector(tower::service_fn(move |_uri: tonic::codegen::http::Uri| {
                let io = client_io
                    .lock()
                    .expect("duplex connector lock")
                    .take()
                    .expect("tonic in-memory duplex connector reused after the first connection");
                async move { Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(io)) }
            }))
            .await?;

        Ok((channel, server))
    }
}
