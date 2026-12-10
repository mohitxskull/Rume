//! Embedded `rume dev` dashboard server.
//!
//! Serves one static HTML page and a small JSON API:
//!
//! - `GET /` → the embedded dashboard
//! - `GET /api/logs` → the CLI-side child-process log ring
//! - `GET /api/*` → proxied to the application's `/_rume/dev/*` endpoints
//!
//! The proxy exists so the browser only ever talks to the dashboard origin:
//! the dev bearer token stays in the CLI process and is never embedded in the
//! page. Only `GET` is proxied.

use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use secrecy::{ExposeSecret, SecretString};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::commands::dev_logs::LogBuffer;

const INDEX_HTML: &str = include_str!("dev_dashboard.html");
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_UPSTREAM_BYTES: usize = 8 * 1024 * 1024;

/// Configuration for the dashboard server.
#[derive(Clone)]
pub struct DashboardConfig {
    /// Address of the running application's HTTP server.
    pub app_addr: SocketAddr,
    /// Bearer token accepted by the app's dev endpoints.
    pub token: SecretString,
    /// Child process log ring.
    pub logs: LogBuffer,
}

impl std::fmt::Debug for DashboardConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DashboardConfig")
            .field("app_addr", &self.app_addr)
            .field("token", &"<redacted>")
            .field("logs", &self.logs)
            .finish()
    }
}

/// A running dashboard server.
pub struct DashboardHandle {
    /// Bound address.
    pub addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl DashboardHandle {
    /// Stops the server and waits for its task.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

/// Binds and serves the dashboard on `bind`.
pub async fn start(bind: SocketAddr, config: DashboardConfig) -> Result<DashboardHandle, String> {
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|err| format!("failed to bind dev dashboard on {bind}: {err}"))?;
    let addr = listener
        .local_addr()
        .map_err(|err| format!("failed to read dev dashboard address: {err}"))?;

    let app: Router = Router::new()
        .route("/", get(index))
        .route("/api/logs", get(logs))
        .fallback(proxy)
        .layer(axum::middleware::from_fn(cross_origin_guard))
        .with_state(config);

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(DashboardHandle {
        addr,
        shutdown: Some(shutdown_tx),
        task,
    })
}

async fn cross_origin_guard(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if rume_ai::cross_origin_rejected(request.headers(), false) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

async fn index() -> impl IntoResponse {
    (
        [(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        )],
        Html(INDEX_HTML),
    )
}

/// Percent-decodes a path, returning `None` on malformed escapes or non-UTF-8.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = input.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Validates the proxied `/api/...` path after percent-decoding.
fn safe_api_rest(path: &str) -> Option<String> {
    let rest = if path == "/api" {
        ""
    } else {
        path.strip_prefix("/api/")?
    };
    let decoded = percent_decode(rest)?;
    if decoded.contains("..")
        || decoded.contains('\\')
        || decoded.contains('\0')
        || decoded.chars().any(char::is_control)
    {
        return None;
    }
    Some(decoded)
}

async fn logs(State(config): State<DashboardConfig>) -> impl IntoResponse {
    #[derive(serde::Serialize)]
    struct LogsResponse {
        count: usize,
        lines: Vec<crate::commands::dev_logs::LogLine>,
    }

    axum::Json(LogsResponse {
        count: config.logs.len(),
        lines: config.logs.snapshot(500),
    })
}

async fn proxy(State(config): State<DashboardConfig>, request: axum::extract::Request) -> Response {
    if request.method() != axum::http::Method::GET {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let path = request.uri().path();
    if !(path == "/api" || path.starts_with("/api/")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(rest) = safe_api_rest(path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let rest = rest.as_str();

    let query = request
        .uri()
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let target = if rest.is_empty() {
        format!("/_rume/dev{query}")
    } else {
        format!("/_rume/dev/{rest}{query}")
    };

    match proxy_get(config.app_addr, config.token.expose_secret(), &target).await {
        Ok((status, content_type, body)) => {
            let mut response = Response::new(axum::body::Body::from(body));
            *response.status_mut() = status;
            if let Ok(value) = HeaderValue::from_str(&content_type) {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            response
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            axum::Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

async fn proxy_get(
    addr: SocketAddr,
    token: &str,
    target: &str,
) -> Result<(StatusCode, String, Vec<u8>), String> {
    // Why no proxy and no redirects: the dashboard only ever talks to the
    // local dev server. Honouring `HTTP_PROXY` or a redirect could forward the
    // bearer token to another host.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(UPSTREAM_TIMEOUT)
        .build()
        .map_err(|err| format!("failed to build dev server client: {err}"))?;

    let url = format!("http://{addr}{target}");
    let mut response = client
        .get(&url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|err| format!("failed to reach dev server at {addr}: {err}"))?;

    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    // Read in chunks so a misbehaving upstream cannot exceed the cap.
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("failed to read dev server response: {err}"))?
    {
        if body.len() + chunk.len() > MAX_UPSTREAM_BYTES {
            return Err(format!(
                "dev server response exceeded {MAX_UPSTREAM_BYTES} bytes"
            ));
        }
        body.extend_from_slice(&chunk);
    }

    Ok((status, content_type, body))
}

#[cfg(test)]
fn parse_http_response(bytes: &[u8]) -> Result<(StatusCode, String, Vec<u8>), String> {
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from dev server".to_string())?;
    let head = std::str::from_utf8(&bytes[..split])
        .map_err(|err| format!("dev server response head is not UTF-8: {err}"))?;
    let body = &bytes[split + 4..];

    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "dev server response has no status line".to_string())?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid dev server status line: {status_line}"))?;
    let status = StatusCode::from_u16(code)
        .map_err(|err| format!("invalid dev server status code {code}: {err}"))?;

    let mut content_type = "application/json".to_string();
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-type" => content_type = value.trim().to_string(),
            "transfer-encoding" if value.to_ascii_lowercase().contains("chunked") => {
                chunked = true;
            }
            _ => {}
        }
    }

    let body = if chunked {
        decode_chunked(body)?
    } else {
        body.to_vec()
    };

    Ok((status, content_type, body))
}

#[cfg(test)]
fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();

    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| "malformed chunked body: missing size line".to_string())?;
        let size_line = std::str::from_utf8(&body[..line_end])
            .map_err(|err| format!("malformed chunk size: {err}"))?;
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|err| format!("invalid chunk size '{size_line}': {err}"))?;

        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err("truncated chunked body".to_string());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn response(body: &str, extra_headers: &str) -> Vec<u8> {
        format!("HTTP/1.1 200 OK\r\n{extra_headers}Connection: close\r\n\r\n{body}").into_bytes()
    }

    #[test]
    fn parses_content_length_and_chunked_responses() {
        let (status, content_type, body) = parse_http_response(&response(
            r#"{"ok":true}"#,
            "Content-Type: application/json\r\n",
        ))
        .expect("plain response");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "application/json");
        assert_eq!(body, br#"{"ok":true}"#);

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n4\r\n\":1}\r\n0\r\n\r\n";
        let (_, _, body) = parse_http_response(chunked).expect("chunked response");
        assert_eq!(body, br#"{"ok":1}"#);
    }

    #[test]
    fn rejects_malformed_responses() {
        assert!(parse_http_response(b"not http").is_err());
        assert!(parse_http_response(b"HTTP/1.1 nope\r\n\r\n").is_err());
        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n")
                .is_err()
        );
    }

    async fn raw_get(addr: SocketAddr, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .expect("write");
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.expect("read");
        let (status, _content_type, body) = parse_http_response(&bytes).expect("response");
        (status.as_u16(), String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn serves_the_embedded_ui_and_the_log_ring() {
        let logs = LogBuffer::new(8);
        logs.push("server", "listening on 127.0.0.1:3000");

        let dashboard = start(
            "127.0.0.1:0".parse().expect("addr"),
            DashboardConfig {
                app_addr: "127.0.0.1:1".parse().expect("addr"),
                token: "dev-token".to_string().into(),
                logs,
            },
        )
        .await
        .expect("dashboard starts");

        let (status, html) = raw_get(dashboard.addr, "/").await;
        assert_eq!(status, 200);
        assert!(html.contains("Rume <span class=\"muted\">dev</span>"));
        assert!(html.contains("data-tab=\"probes\""));
        assert!(html.contains("data-panel=\"probes\""));
        assert!(html.contains("get(\"probes\")"));
        assert!(
            !html.contains("dev-token"),
            "token must never reach the page"
        );

        let (status, logs) = raw_get(dashboard.addr, "/api/logs").await;
        assert_eq!(status, 200);
        assert!(logs.contains("listening on 127.0.0.1:3000"));

        dashboard.shutdown().await;
    }

    #[tokio::test]
    async fn proxies_get_requests_with_the_bearer_token() {
        let upstream = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let upstream_addr = upstream.local_addr().expect("addr");

        let seen = tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            loop {
                let read = socket.read(&mut buffer).await.expect("read");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}",
                )
                .await
                .expect("write");
            request
        });

        let dashboard = start(
            "127.0.0.1:0".parse().expect("addr"),
            DashboardConfig {
                app_addr: upstream_addr,
                token: "dev-token".to_string().into(),
                logs: LogBuffer::new(8),
            },
        )
        .await
        .expect("dashboard starts");

        let (status, body) = raw_get(dashboard.addr, "/api/info").await;
        assert_eq!(status, 200);
        assert_eq!(body, r#"{"ok":true}"#);

        let request = seen.await.expect("upstream join");
        assert!(request.starts_with("GET /_rume/dev/info HTTP/1.1\r\n"));
        // Header names are case-insensitive and the client may lowercase them.
        let authorization = request
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.trim());
        assert_eq!(authorization, Some("Bearer dev-token"));

        dashboard.shutdown().await;
    }

    async fn raw_request(addr: SocketAddr, request: &str) -> u16 {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.expect("read");
        parse_http_response(&bytes).expect("response").0.as_u16()
    }

    #[tokio::test]
    async fn rejects_dns_rebinding_hosts_duplicate_origins_and_encoded_traversal() {
        let config = DashboardConfig {
            app_addr: "127.0.0.1:1".parse().expect("addr"),
            token: "super-secret-token".to_string().into(),
            logs: LogBuffer::new(8),
        };
        assert!(
            !format!("{config:?}").contains("super-secret-token"),
            "Debug must never expose the bearer token"
        );

        let dashboard = start("127.0.0.1:0".parse().expect("addr"), config)
            .await
            .expect("dashboard starts");
        let addr = dashboard.addr;

        // DNS rebinding: a browser-visible non-loopback Host.
        let evil_host = "GET /api/logs HTTP/1.1\r\nHost: evil.com\r\nConnection: close\r\n\r\n";
        assert_eq!(raw_request(addr, evil_host).await, 403);

        // Cross-origin browser request.
        let cross_origin = format!(
            "GET /api/logs HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.com\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(raw_request(addr, &cross_origin).await, 403);

        // Duplicate Origin values are ambiguous.
        let duplicate_origin = format!(
            "GET /api/logs HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nOrigin: http://evil.com\r\nConnection: close\r\n\r\n"
        );
        assert_eq!(raw_request(addr, &duplicate_origin).await, 403);

        // Percent-encoded traversal.
        let encoded =
            format!("GET /api/%2e%2e/secret HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        assert_eq!(raw_request(addr, &encoded).await, 400);

        // `/apifoo` must not become `/_rume/devfoo`.
        let (status, _) = raw_get(addr, "/apifoo").await;
        assert_eq!(status, 404);

        dashboard.shutdown().await;
    }

    #[tokio::test]
    async fn proxy_rejects_traversal_and_non_get() {
        let dashboard = start(
            "127.0.0.1:0".parse().expect("addr"),
            DashboardConfig {
                app_addr: "127.0.0.1:1".parse().expect("addr"),
                token: "dev-token".to_string().into(),
                logs: LogBuffer::new(8),
            },
        )
        .await
        .expect("dashboard starts");

        let (status, _) = raw_get(dashboard.addr, "/api/../secret").await;
        assert_eq!(status, 400);

        let mut stream = TcpStream::connect(dashboard.addr).await.expect("connect");
        stream
            .write_all(
                format!(
                    "POST /api/info HTTP/1.1\r\nHost: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    dashboard.addr
                )
                .as_bytes(),
            )
            .await
            .expect("write");
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.expect("read");
        let (status, _, _) = parse_http_response(&bytes).expect("response");
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

        dashboard.shutdown().await;
    }
}
