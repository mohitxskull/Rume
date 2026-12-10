//! Plain-HTTP connection acceptor with bounded concurrency and header timeouts.
//!
//! `axum::serve` exposes neither a connection cap nor a header read timeout;
//! this mirrors the TLS acceptor so plain deployments get the same slowloris
//! and connection-flood limits.

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::Request;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as AutoConnBuilder;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::Service;

/// Default cap on concurrent plain-HTTP connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 4096;

/// Default time allowed to read a request's headers.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Limits applied to plain-HTTP connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlainServeConfig {
    /// Maximum concurrent connections (and in-flight handshakes).
    pub max_connections: usize,
    /// How long a peer may take to send a complete request head.
    pub header_read_timeout: Duration,
    /// Cap on concurrent HTTP/2 streams per connection.
    pub http2_max_concurrent_streams: u32,
}

impl Default for PlainServeConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
            http2_max_concurrent_streams: 256,
        }
    }
}

/// Backoff after non-connection `accept()` errors (`EMFILE`/`ENFILE`) to avoid
/// a 100% CPU spin-loop under file-descriptor exhaustion.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

fn is_connection_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
    )
}

#[derive(Clone)]
struct ConnectInfoService {
    router: Router<()>,
    peer_addr: SocketAddr,
}

impl<B> Service<Request<B>> for ConnectInfoService
where
    Router<()>: Service<Request<B>>,
{
    type Response = <Router<()> as Service<Request<B>>>::Response;
    type Error = <Router<()> as Service<Request<B>>>::Error;
    type Future = <Router<()> as Service<Request<B>>>::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.router.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        req.extensions_mut().insert(ConnectInfo(self.peer_addr));
        self.router.call(req)
    }
}

/// Serves `router` on `listener` until `shutdown_signal` resolves, then drains
/// in-flight connections within `drain_timeout`.
pub async fn serve_plain_listener<F, D>(
    listener: TcpListener,
    router: Router<()>,
    config: PlainServeConfig,
    shutdown_signal: F,
    drain_timeout: D,
) -> Result<(), std::io::Error>
where
    F: Future<Output = ()> + Send,
    D: Fn() -> Duration,
{
    let graceful = GracefulShutdown::new();
    let mut conn_builder = AutoConnBuilder::new(TokioExecutor::new());
    conn_builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(config.header_read_timeout);
    conn_builder
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(config.http2_max_concurrent_streams)
        .keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(20));

    let semaphore = Arc::new(Semaphore::new(config.max_connections));
    let mut connections = tokio::task::JoinSet::new();
    tokio::pin!(shutdown_signal);

    loop {
        let permit = tokio::select! {
            biased;
            () = &mut shutdown_signal => break,
            permit = Arc::clone(&semaphore).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        tokio::select! {
            biased;
            () = &mut shutdown_signal => {
                drop(permit);
                break;
            }
            accept_res = listener.accept() => {
                let (tcp_stream, peer_addr) = match accept_res {
                    Ok(pair) => pair,
                    Err(err) => {
                        drop(permit);
                        if is_connection_error(&err) {
                            tracing::debug!(error = %err, "TCP connection accept error");
                        } else {
                            tracing::warn!(error = %err, "TCP accept error; backing off");
                            tokio::select! {
                                biased;
                                () = &mut shutdown_signal => break,
                                () = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => {}
                            }
                        }
                        continue;
                    }
                };

                let router = router.clone();
                let watcher = graceful.watcher();
                let conn_builder = conn_builder.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    let io = TokioIo::new(tcp_stream);
                    let service = TowerToHyperService::new(ConnectInfoService { router, peer_addr });
                    let conn = conn_builder.serve_connection_with_upgrades(io, service);
                    if let Err(err) = watcher.watch(conn).await {
                        tracing::debug!(peer = %peer_addr, error = %err, "HTTP connection error");
                    }
                });
            }
        }
    }

    drop(listener);

    let remaining = drain_timeout();
    if tokio::time::timeout(remaining, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!(
            timeout_secs = remaining.as_secs_f64(),
            "plain-HTTP graceful shutdown drain timed out; forcing remaining connections closed"
        );
        connections.abort_all();
    }
    while connections.join_next().await.is_some() {}

    Ok(())
}
