//! Optional Streamable HTTP transport for the project MCP server.
//!
//! The transport is stateless: `POST /mcp` carries one JSON-RPC request or
//! batch, `GET /mcp` with `Accept: text/event-stream` returns a bounded SSE
//! stream (one endpoint event followed by keep-alive comments), and
//! `DELETE /mcp` is refused. No session id is issued or retained.
//!
//! Every request is authenticated with a bearer token unless the server was
//! explicitly started with `--no-auth` on a loopback bind. Tokens are compared
//! in constant time and never logged.

use std::convert::Infallible;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Version, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use futures_util::stream::{self, StreamExt};
use rume_foundation::error::{ExposeSecret, SecretString};
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

use crate::error::McpError;
use crate::protocol::{Id, Response as RpcResponse};
use crate::server::McpServer;

/// Maximum accepted `POST /mcp` body size.
pub const MAX_HTTP_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Interval between SSE keep-alive comments.
pub const SSE_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// A bearer token that never appears in `Debug` output and is zeroized on drop.
#[derive(Clone)]
pub struct McpToken(SecretString);

impl McpToken {
    /// Validates and wraps an HTTP bearer token.
    ///
    /// Tokens are restricted to the RFC 6750 `b64token` characters so they can
    /// never inject a malformed `Authorization` header.
    pub fn new(token: impl Into<String>) -> Result<Self, String> {
        let token = token.into();
        if token.is_empty() {
            return Err("MCP HTTP bearer token must not be empty".to_string());
        }
        if !token.bytes().all(is_token_byte) {
            return Err(
                "MCP HTTP bearer token contains characters that are not allowed in an HTTP bearer token"
                    .to_string(),
            );
        }
        Ok(Self(SecretString::from(token)))
    }

    /// Constant-time comparison against a presented token.
    fn matches(&self, candidate: &str) -> bool {
        self.0
            .expose_secret()
            .as_bytes()
            .ct_eq(candidate.as_bytes())
            .into()
    }
}

impl fmt::Debug for McpToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("McpToken([REDACTED])")
    }
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/' | b'=')
}

#[derive(Clone)]
enum HttpAuth {
    Bearer(McpToken),
    None,
}

/// Validated configuration for the Streamable HTTP transport.
///
/// Construction fails closed: a non-loopback bind requires both
/// `allow_remote` and a bearer token, and `no_auth` is only accepted on a
/// loopback bind.
#[derive(Clone)]
pub struct HttpTransportConfig {
    addr: SocketAddr,
    auth: HttpAuth,
    allow_remote: bool,
}

impl fmt::Debug for HttpTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpTransportConfig")
            .field("addr", &self.addr)
            .field(
                "auth",
                &match self.auth {
                    HttpAuth::Bearer(_) => "bearer",
                    HttpAuth::None => "none",
                },
            )
            .field("allow_remote", &self.allow_remote)
            .finish()
    }
}

impl HttpTransportConfig {
    /// Validates a transport configuration.
    ///
    /// `token` comes from `--token` or `RUME_MCP_TOKEN`; `no_auth` disables
    /// bearer auth and is only allowed on a loopback bind.
    pub fn new(
        addr: SocketAddr,
        token: Option<String>,
        allow_remote: bool,
        no_auth: bool,
    ) -> Result<Self, String> {
        if no_auth && token.is_some() {
            return Err("--no-auth cannot be combined with a bearer token".to_string());
        }
        let auth = match token {
            Some(token) => HttpAuth::Bearer(McpToken::new(token)?),
            None => HttpAuth::None,
        };

        if addr.ip().is_loopback() {
            if matches!(auth, HttpAuth::None) && !no_auth {
                return Err(
                    "MCP HTTP requires a bearer token (--token or RUME_MCP_TOKEN); pass --no-auth to disable auth on loopback"
                        .to_string(),
                );
            }
        } else {
            if !allow_remote {
                return Err(format!(
                    "refusing to bind MCP HTTP to non-loopback address {addr} without --allow-remote"
                ));
            }
            if no_auth {
                return Err("--no-auth is only allowed for a loopback MCP HTTP bind".to_string());
            }
            if matches!(auth, HttpAuth::None) {
                return Err(
                    "a bearer token is required for a non-loopback MCP HTTP bind (--token or RUME_MCP_TOKEN)"
                        .to_string(),
                );
            }
        }

        Ok(Self {
            addr,
            auth,
            allow_remote,
        })
    }

    /// Address the transport binds.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Whether HTTP requests must present a bearer token.
    pub fn requires_auth(&self) -> bool {
        matches!(self.auth, HttpAuth::Bearer(_))
    }

    /// Whether a non-loopback bind was explicitly allowed.
    pub fn allows_remote(&self) -> bool {
        self.allow_remote
    }

    /// Builds the stateless `/mcp` router.
    pub fn router(&self, server: Arc<McpServer>) -> Router {
        let state = HttpState {
            server,
            auth: self.auth.clone(),
            allow_remote: self.allow_remote,
        };
        Router::new()
            .route("/mcp", post(post_mcp).get(get_mcp).delete(delete_mcp))
            .layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state)
    }

    /// Binds [`Self::addr`] and serves until the process is stopped.
    pub async fn serve(self, server: Arc<McpServer>) -> std::io::Result<()> {
        let listener = TcpListener::bind(self.addr).await?;
        self.serve_on(listener, server).await
    }

    /// Serves on an already-bound listener.
    pub async fn serve_on(
        self,
        listener: TcpListener,
        server: Arc<McpServer>,
    ) -> std::io::Result<()> {
        let addr = listener.local_addr()?;
        eprintln!(
            "rume mcp: Streamable HTTP listening on http://{addr}/mcp (stateless; POST requests, GET SSE)"
        );
        axum::serve(listener, self.router(server)).await
    }
}

#[derive(Clone)]
struct HttpState {
    server: Arc<McpServer>,
    auth: HttpAuth,
    allow_remote: bool,
}

/// Bearer-auth middleware for every HTTP request.
async fn authenticate(
    State(state): State<HttpState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let response = if let Some(rejection) = reject_cross_origin(&state, request.headers()) {
        rejection
    } else if authorized(&state.auth, request.headers()) {
        next.run(request).await
    } else {
        unauthorized()
    };
    eprintln!(
        "[rume mcp http] {method} {path} -> {}",
        response.status().as_u16()
    );
    response
}

/// Rejects cross-origin browser requests (DNS rebinding) before auth.
///
/// A loopback-bound server must only see loopback `Host` values, and any
/// `Origin` must be same-origin with the `Host` that reached us.
/// Returns `true` when `Host`/`Origin` headers indicate a cross-origin or
/// non-loopback browser request (DNS rebinding).
///
/// Shared by every loopback-bound local server (MCP HTTP transport and the CLI
/// dev dashboard) so the guard has one implementation.
pub fn cross_origin_rejected(headers: &HeaderMap, allow_remote: bool) -> bool {
    let host = match headers.get(header::HOST) {
        Some(value) => match value.to_str() {
            Ok(value) => Some(value),
            // Why: a non-UTF-8 Host is attacker-controlled and cannot be
            // compared safely; skipping the check would fail open.
            Err(_) => return true,
        },
        None => None,
    };
    let host_authority = host.and_then(parse_authority);
    if host.is_some() && host_authority.is_none() {
        return true;
    }
    if !allow_remote {
        let Some(host_authority) = host_authority.as_ref() else {
            return true;
        };
        if !is_loopback_authority(host_authority) {
            return true;
        }
    }
    if let Some(host_authority) = host_authority.as_ref() {
        let mut origins = headers.get_all(header::ORIGIN).iter();
        if let Some(origin) = origins.next() {
            if origins.next().is_some() {
                // Why: multiple Origin values are ambiguous; never pick one.
                return true;
            }
            let Ok(origin) = origin.to_str() else {
                return true;
            };
            if !origin_matches_authority(origin, host_authority, !allow_remote) {
                return true;
            }
        }
    } else if headers.contains_key(header::ORIGIN) {
        return true;
    }
    false
}

fn reject_cross_origin(state: &HttpState, headers: &HeaderMap) -> Option<Response> {
    cross_origin_rejected(headers, state.allow_remote)
        .then(|| StatusCode::FORBIDDEN.into_response())
}

/// Parses a `Host`/`Origin` authority, rejecting userinfo and malformed values.
///
/// `Authority` alone still accepts `user@host`, and its `host()` accessor
/// silently discards the userinfo, so `127.0.0.1:80@evil.com` would look like
/// `evil.com`. Userinfo has no legitimate place in these headers.
fn parse_authority(value: &str) -> Option<axum::http::uri::Authority> {
    let value = value.trim();
    if value.contains('@') {
        return None;
    }
    let authority: axum::http::uri::Authority = value.parse().ok()?;
    // Why: the Authority parser accepts `[::1]evil.com`; a bracketed host may
    // only be followed by an optional `:port`.
    if let Some(rest) = value.strip_prefix('[') {
        let (_, after) = rest.split_once(']')?;
        if !after.is_empty() && !after.starts_with(':') {
            return None;
        }
    }
    Some(authority)
}

fn is_loopback_authority(authority: &axum::http::uri::Authority) -> bool {
    let host = authority.host();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

fn origin_matches_authority(
    origin: &str,
    host: &axum::http::uri::Authority,
    require_plain_http: bool,
) -> bool {
    let Ok(uri) = origin.parse::<axum::http::Uri>() else {
        return false;
    };
    let scheme = uri.scheme_str();
    // Why: a loopback listener is plain HTTP; an `https` Origin cannot be
    // same-origin with it even when both omit an explicit port.
    if require_plain_http && scheme != Some("http") {
        return false;
    }
    if !matches!(scheme, Some("http" | "https")) {
        return false;
    }
    // An Origin is a scheme + authority only; a path or query is malformed.
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    let Some(origin) = parse_authority(authority.as_str()) else {
        return false;
    };
    if !origin.host().eq_ignore_ascii_case(host.host()) {
        return false;
    }
    // Why: ports are part of the origin. A missing port means the scheme
    // default, which cannot be inferred for a bare Host header, so only compare
    // explicit-to-explicit or absent-to-absent and fail closed otherwise.
    match (origin.port_u16(), host.port_u16()) {
        (Some(origin), Some(host)) => origin == host,
        (None, None) => true,
        _ => false,
    }
}

fn authorized(auth: &HttpAuth, headers: &HeaderMap) -> bool {
    match auth {
        HttpAuth::None => true,
        HttpAuth::Bearer(token) => headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .is_some_and(|(_, candidate)| token.matches(candidate.trim())),
    }
}

fn unauthorized() -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

async fn post_mcp(State(state): State<HttpState>, headers: HeaderMap, body: Body) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }

    let bytes = match axum::body::to_bytes(body, MAX_HTTP_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(_) => return parse_error("request body is not valid UTF-8"),
    };
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => return parse_error(&error.to_string()),
    };

    match state.server.handle_value(value).await {
        Some(response) => rpc_json(StatusCode::OK, response),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn get_mcp(headers: HeaderMap, version: Version) -> Response {
    if !accepts_media_type(&headers, "text/event-stream") {
        return method_not_allowed(HeaderValue::from_static("POST"));
    }

    let endpoint = Event::default().event("endpoint").data("/mcp");
    // Bounded: one endpoint event, then keep-alive comments only. The stream
    // owns its timer, so dropping the response body cancels it without a task.
    let events = stream::iter([Ok::<_, Infallible>(endpoint)]).chain(stream::pending());
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(SSE_KEEP_ALIVE).text("keep-alive"))
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    if version <= Version::HTTP_11 {
        headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    }
    response
}

async fn delete_mcp() -> Response {
    method_not_allowed(HeaderValue::from_static("GET, POST"))
}

fn method_not_allowed(allow: HeaderValue) -> Response {
    let error = RpcResponse::failure(
        Id::Null,
        &McpError::InvalidRequest(
            "stateless MCP endpoint: use POST for requests, or GET with Accept: text/event-stream for the SSE stream"
                .to_string(),
        ),
    );
    let mut response = rpc_json(StatusCode::METHOD_NOT_ALLOWED, error.into_value());
    let headers = response.headers_mut();
    headers.insert(header::ALLOW, allow);
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    response
}

fn parse_error(message: &str) -> Response {
    let error = RpcResponse::failure(Id::Null, &McpError::Parse(message.to_string()));
    rpc_json(StatusCode::BAD_REQUEST, error.into_value())
}

fn rpc_json(status: StatusCode, value: Value) -> Response {
    let mut response = Json(value).into_response();
    *response.status_mut() = status;
    response
}

/// Whether `Accept` lists `media_type` with a non-zero quality.
fn accepts_media_type(headers: &HeaderMap, media_type: &str) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| {
            accept.split(',').any(|part| {
                let mut params = part.split(';');
                let media = params.next().unwrap_or_default().trim();
                if !media.eq_ignore_ascii_case(media_type) {
                    return false;
                }
                !params.any(|param| {
                    param
                        .trim()
                        .split_once('=')
                        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                        .and_then(|(_, value)| value.trim().parse::<f32>().ok())
                        .is_some_and(|quality| quality <= 0.0)
                })
            })
        })
}

#[cfg(test)]
mod tests {
    use axum::http::Request;
    use rume_manifest::{ManifestBuilder, ProjectInfo, RouteEntry};
    use tower::ServiceExt;

    use super::*;
    use crate::snapshot::ProjectSnapshot;

    fn server() -> Arc<McpServer> {
        let manifest = ManifestBuilder::new(ProjectInfo::new("http-test"))
            .route(RouteEntry::new("GET", "/orders").named("orders.index"))
            .route(RouteEntry::new("POST", "/orders").named("orders.create"))
            .build()
            .expect("valid manifest");
        Arc::new(McpServer::new(ProjectSnapshot::new(manifest)))
    }

    fn config(token: Option<&str>) -> HttpTransportConfig {
        HttpTransportConfig::new(
            "127.0.0.1:9401".parse().expect("address"),
            token.map(str::to_string),
            false,
            token.is_none(),
        )
        .expect("valid config")
    }

    fn app(config: &HttpTransportConfig) -> Router {
        config.router(server())
    }

    async fn send(app: &Router, request: Request<Body>) -> Response {
        app.clone().oneshot(request).await.expect("router responds")
    }

    fn post(body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "127.0.0.1:9401")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request")
    }

    fn authorized(mut request: Request<Body>, token: &str) -> Request<Body> {
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("header"),
        );
        request
    }

    fn get(accept: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri("/mcp")
            .header(header::HOST, "127.0.0.1:9401")
            .header(header::ACCEPT, accept)
            .body(Body::empty())
            .expect("request")
    }

    async fn json_body(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), MAX_HTTP_REQUEST_BYTES)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("JSON body")
    }

    #[test]
    fn mcp_token_debug_never_exposes_the_secret() {
        let secret = "super-secret-bearer";
        let token = McpToken::new(secret).expect("valid token");
        assert_eq!(format!("{token:?}"), "McpToken([REDACTED])");

        let config = HttpTransportConfig::new(
            "127.0.0.1:9401".parse().expect("address"),
            Some(secret.to_string()),
            false,
            false,
        )
        .expect("valid config");
        let debug = format!("{config:?}");
        assert!(!debug.contains(secret), "{debug}");
    }

    #[tokio::test]
    async fn post_dispatches_initialize_tools_list_and_call() {
        let app = app(&config(Some("s3cret")));

        let initialize = send(
            &app,
            authorized(
                post(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
                "s3cret",
            ),
        )
        .await;
        assert_eq!(initialize.status(), StatusCode::OK);
        assert_eq!(
            initialize.headers()[header::CONTENT_TYPE],
            "application/json"
        );
        let initialize = json_body(initialize).await;
        assert_eq!(initialize["result"]["serverInfo"]["name"], "rume-mcp");

        let list = send(
            &app,
            authorized(
                post(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#),
                "s3cret",
            ),
        )
        .await;
        let list = json_body(list).await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"list_routes"));

        let call = send(
            &app,
            authorized(
                post(
                    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_routes","arguments":{}}}"#,
                ),
                "s3cret",
            ),
        )
        .await;
        let call = json_body(call).await;
        let text = call["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text");
        let text: Value = serde_json::from_str(text).expect("tool JSON");
        assert_eq!(text["count"], 2);
    }

    #[tokio::test]
    async fn post_handles_batches_and_notifications() {
        let app = app(&config(None));

        let batch = send(
            &app,
            post(
                r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#,
            ),
        )
        .await;
        assert_eq!(batch.status(), StatusCode::OK);
        let batch = json_body(batch).await;
        assert_eq!(batch.as_array().expect("batch response").len(), 2);

        let notification = send(
            &app,
            post(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
        )
        .await;
        assert_eq!(notification.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn invalid_json_is_a_bad_request_parse_error() {
        let app = app(&config(None));
        let response = send(&app, post("this is not json")).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = json_body(response).await;
        assert_eq!(body["jsonrpc"], "2.0");
        assert_eq!(body["id"], Value::Null);
        assert_eq!(body["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn post_rejects_cross_origin_and_non_loopback_hosts() {
        let app = app(&config(None));
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        // DNS rebinding: a browser-visible non-loopback Host reaches a loopback bind.
        let mut rebound = post(ping);
        rebound
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_static("evil.example:9401"));
        assert_eq!(send(&app, rebound).await.status(), StatusCode::FORBIDDEN);

        // Cross-origin page posting to the loopback server.
        let mut cross_origin = post(ping);
        cross_origin
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_static("127.0.0.1:9401"));
        cross_origin.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("http://evil.example"),
        );
        assert_eq!(
            send(&app, cross_origin).await.status(),
            StatusCode::FORBIDDEN
        );

        // Same-origin requests keep working.
        let mut same_origin = post(ping);
        same_origin
            .headers_mut()
            .insert(header::HOST, HeaderValue::from_static("127.0.0.1:9401"));
        same_origin.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9401"),
        );
        assert_eq!(send(&app, same_origin).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn post_requires_a_json_content_type() {
        let app = app(&config(None));
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "127.0.0.1:9401")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .expect("request");
        assert_eq!(
            send(&app, request).await.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[tokio::test]
    async fn bearer_auth_rejects_missing_wrong_and_malformed_tokens() {
        let app = app(&config(Some("s3cret")));
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

        for request in [post(ping), authorized(post(ping), "wrong"), {
            let mut request = post(ping);
            request.headers_mut().insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("Basic czNjcmV0"),
            );
            request
        }] {
            let response = send(&app, request).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
        }

        let response = send(&app, authorized(post(ping), "s3cret")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await["result"], serde_json::json!({}));
    }

    #[test]
    fn http_config_fails_closed() {
        let loopback: SocketAddr = "127.0.0.1:9401".parse().expect("address");
        let loopback_v6: SocketAddr = "[::1]:9401".parse().expect("address");
        let remote: SocketAddr = "0.0.0.0:9401".parse().expect("address");

        assert!(HttpTransportConfig::new(loopback, None, false, false).is_err());
        assert!(HttpTransportConfig::new(loopback, None, false, true).is_ok());
        assert!(HttpTransportConfig::new(loopback_v6, None, false, true).is_ok());
        assert!(HttpTransportConfig::new(loopback, Some("t".into()), false, true).is_err());
        assert!(HttpTransportConfig::new(loopback, Some("t".into()), false, false).is_ok());

        assert!(HttpTransportConfig::new(remote, Some("t".into()), false, false).is_err());
        assert!(HttpTransportConfig::new(remote, None, true, false).is_err());
        assert!(HttpTransportConfig::new(remote, Some("t".into()), true, true).is_err());
        assert!(HttpTransportConfig::new(remote, Some("t".into()), true, false).is_ok());

        assert!(
            HttpTransportConfig::new(loopback, Some("bad token".into()), false, false).is_err()
        );
        assert!(HttpTransportConfig::new(loopback, Some(String::new()), false, false).is_err());

        let token =
            HttpTransportConfig::new(loopback, Some("s3cret".into()), false, false).expect("valid");
        assert!(token.requires_auth());
        assert!(!token.allows_remote());
        assert!(!format!("{token:?}").contains("s3cret"));
        assert_eq!(token.addr(), loopback);
    }

    #[tokio::test]
    async fn get_sse_streams_endpoint_event_and_rejects_other_accepts() {
        let app = app(&config(None));
        let response = send(&app, get("text/event-stream")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers()[header::CONTENT_TYPE]
                .to_str()
                .expect("content type")
                .starts_with("text/event-stream")
        );

        let mut stream = response.into_body().into_data_stream();
        let chunk = stream.next().await.expect("first chunk").expect("chunk");
        let text = String::from_utf8(chunk.to_vec()).expect("utf-8");
        assert!(text.contains("event: endpoint"), "{text}");
        assert!(text.contains("data: /mcp"), "{text}");

        let not_allowed = send(&app, get("application/json")).await;
        assert_eq!(not_allowed.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(not_allowed.headers()[header::ALLOW], "POST");
    }

    #[tokio::test]
    async fn delete_is_refused() {
        let app = app(&config(None));
        let response = send(
            &app,
            Request::builder()
                .method("DELETE")
                .uri("/mcp")
                .header(header::HOST, "127.0.0.1:9401")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn dropping_the_sse_stream_leaves_no_task_behind() {
        let app = app(&config(None));
        let baseline = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();

        let response = send(&app, get("text/event-stream")).await;
        let mut stream = response.into_body().into_data_stream();
        let _ = stream.next().await.expect("first chunk");
        drop(stream);
        tokio::task::yield_now().await;

        assert_eq!(
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks(),
            baseline,
            "dropping the SSE body must cancel the stream without a spawned task"
        );
    }

    #[tokio::test]
    async fn serve_on_answers_over_a_real_listener() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("address");
        let config = HttpTransportConfig::new(addr, Some("s3cret".into()), false, false)
            .expect("valid config");
        let task = tokio::spawn(config.serve_on(listener, server()));

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );

        let mut socket = tokio::net::TcpStream::connect(addr).await.expect("connect");
        socket
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut buffer = [0u8; 512];
        let read = socket.read(&mut buffer).await.expect("read response");
        let response = String::from_utf8_lossy(&buffer[..read]);
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");

        socket
            .write_all(
                format!(
                    "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer s3cret\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("write authorized request");
        let read = socket
            .read(&mut buffer)
            .await
            .expect("read authorized response");
        let response = String::from_utf8_lossy(&buffer[..read]);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");

        task.abort();
        let _ = task.await;
    }

    fn state(allow_remote: bool) -> HttpState {
        HttpState {
            server: server(),
            auth: HttpAuth::None,
            allow_remote,
        }
    }

    fn headers(pairs: &[(header::HeaderName, &[u8])]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                name.clone(),
                HeaderValue::from_bytes(value).expect("header"),
            );
        }
        headers
    }

    #[test]
    fn authority_parsing_rejects_userinfo_and_trailing_garbage() {
        assert!(parse_authority("127.0.0.1:9401").is_some());
        assert!(parse_authority("[::1]:9401").is_some());
        assert!(
            parse_authority("127.0.0.1:80@evil.com").is_none(),
            "userinfo must never be stripped into a trusted host"
        );
        assert!(parse_authority("[::1]evil.com").is_none());
        assert!(parse_authority("").is_none());
    }

    #[test]
    fn origin_comparison_is_port_and_scheme_sensitive() {
        let host = parse_authority("127.0.0.1:9401").expect("authority");
        assert!(origin_matches_authority(
            "http://127.0.0.1:9401",
            &host,
            true
        ));
        assert!(
            !origin_matches_authority("http://127.0.0.1:8080", &host, true),
            "another local port is a different origin"
        );
        assert!(!origin_matches_authority("http://127.0.0.1", &host, true));
        assert!(
            !origin_matches_authority("https://127.0.0.1:9401", &host, true),
            "a plain-HTTP listener cannot share an https origin"
        );
        assert!(!origin_matches_authority(
            "http://127.0.0.1:9401/x",
            &host,
            true
        ));
        assert!(!origin_matches_authority(
            "http://127.0.0.1:9401?q=1",
            &host,
            true
        ));
        assert!(!origin_matches_authority(
            "http://user@127.0.0.1:9401",
            &host,
            true
        ));
        assert!(!origin_matches_authority("null", &host, true));
        assert!(!origin_matches_authority(
            "ftp://127.0.0.1:9401",
            &host,
            true
        ));

        let bare = parse_authority("127.0.0.1").expect("authority");
        assert!(origin_matches_authority("http://127.0.0.1", &bare, true));
        assert!(!origin_matches_authority("https://127.0.0.1", &bare, true));
    }

    #[test]
    fn cross_origin_guard_fails_closed() {
        let state = state(false);
        // Non-UTF-8 Host must be rejected, not skipped.
        assert!(
            reject_cross_origin(
                &state,
                &headers(&[(header::HOST, b"\xff"), (header::ORIGIN, b"http://x")])
            )
            .is_some()
        );
        // Missing Host on a loopback-only server must be rejected.
        assert!(reject_cross_origin(&state, &HeaderMap::new()).is_some());
        // Cross-port Origin over loopback is rejected.
        assert!(
            reject_cross_origin(
                &state,
                &headers(&[
                    (header::HOST, b"127.0.0.1:9401"),
                    (header::ORIGIN, b"http://127.0.0.1:8080"),
                ])
            )
            .is_some()
        );
        // Multiple Origin headers are ambiguous and rejected.
        let mut multiple = headers(&[(header::HOST, b"127.0.0.1:9401")]);
        multiple.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:9401"),
        );
        multiple.append(
            header::ORIGIN,
            HeaderValue::from_static("http://evil.example"),
        );
        assert!(reject_cross_origin(&state, &multiple).is_some());
        // Same-origin loopback is accepted.
        assert!(
            reject_cross_origin(
                &state,
                &headers(&[
                    (header::HOST, b"127.0.0.1:9401"),
                    (header::ORIGIN, b"http://127.0.0.1:9401"),
                ])
            )
            .is_none()
        );
    }
}
