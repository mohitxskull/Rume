//! Fluent HTTP request builder for tests.
//!
//! [`TestClient`] is a zero-cost handle over a [`TestApp`]. Each method returns a
//! [`TestRequest`] that implements [`IntoFuture`], so a request reads like:
//!
//! ```
//! use axum::{Router, routing::post};
//! use rume_testing::TestApp;
//! use serde_json::json;
//!
//! # async fn example() {
//! let app = TestApp::new(Router::new().route("/users", post(|| async { "created" })));
//! app.client()
//!     .post("/users")
//!     .json(&json!({ "name": "Taylor" }))
//!     .await
//!     .assert_ok();
//! # }
//! ```

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, LOCATION, REFERER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use serde::Serialize;

use rume_foundation::time::TestClock;
use rume_security::auth::api_key::ApiKeyStore;
use rume_security::auth::identity::AuthUser;
use rume_security::auth::session::SessionStore;

use crate::app::{TestApp, TestResponse};

const MAX_REDIRECTS: usize = 5;

/// Cookie name/value pairs persisted by a [`TestClient`].
type CookieJar = BTreeMap<String, String>;

/// A reusable request factory over an in-memory or TCP transport.
///
/// [`TestApp::client`](crate::TestApp::client) and
/// [`TestServer::client`](crate::TestServer::client) both return this type, so
/// the same request builder works against either transport.
#[derive(Clone, Debug)]
pub struct TestClient {
    transport: Transport,
    cookies: Arc<Mutex<CookieJar>>,
    save_cookies: bool,
}

#[derive(Clone, Debug)]
enum Transport {
    InMemory(Arc<TestApp>),
    Tcp(TcpTransport),
}

#[derive(Clone, Debug)]
struct TcpTransport {
    base_url: String,
    client: reqwest::Client,
}

impl TestClient {
    pub(crate) fn in_memory(app: TestApp) -> Self {
        Self {
            transport: Transport::InMemory(Arc::new(app)),
            cookies: Arc::new(Mutex::new(CookieJar::new())),
            save_cookies: false,
        }
    }

    pub(crate) fn tcp(base_url: String, client: reqwest::Client) -> Self {
        Self {
            transport: Transport::Tcp(TcpTransport { base_url, client }),
            cookies: Arc::new(Mutex::new(CookieJar::new())),
            save_cookies: false,
        }
    }

    /// Persists cookies set by responses and sends them on later requests.
    pub fn save_cookies(mut self, enabled: bool) -> Self {
        self.save_cookies = enabled;
        self
    }

    /// Begins a `GET` request.
    pub fn get(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::GET, uri)
    }

    /// Begins a `POST` request.
    pub fn post(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::POST, uri)
    }

    /// Begins a `POST` request with a JSON body.
    pub fn post_json<T: Serialize>(&self, uri: impl Into<String>, value: &T) -> TestRequest<'_> {
        self.post(uri).json(value)
    }

    /// Begins a `PUT` request.
    pub fn put(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::PUT, uri)
    }

    /// Begins a `PATCH` request.
    pub fn patch(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::PATCH, uri)
    }

    /// Begins a `DELETE` request.
    pub fn delete(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::DELETE, uri)
    }

    /// Begins a `HEAD` request.
    pub fn head(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::HEAD, uri)
    }

    /// Begins an `OPTIONS` request.
    pub fn options(&self, uri: impl Into<String>) -> TestRequest<'_> {
        self.request(Method::OPTIONS, uri)
    }

    /// Sends a GraphQL query (or mutation) with optional variables to `/graphql`.
    pub async fn graphql(
        &self,
        query: impl Into<String>,
        variables: serde_json::Value,
    ) -> TestResponse {
        let body = serde_json::json!({
            "query": query.into(),
            "variables": variables,
        });
        self.post("/graphql").json(body).await
    }

    /// Begins a request with an arbitrary method.
    pub fn request(&self, method: Method, uri: impl Into<String>) -> TestRequest<'_> {
        TestRequest {
            client: self,
            method,
            uri: uri.into(),
            headers: HeaderMap::new(),
            body: Vec::new(),
            peer_addr: None,
            follow_redirects: false,
            auth_user: None,
            clock: None,
            save_cookies: self.save_cookies,
        }
    }
}

impl TestApp {
    /// Returns a reusable [`TestClient`] for fluent requests.
    pub fn client(&self) -> TestClient {
        TestClient::in_memory(TestApp::new(self.router().clone()))
    }
}

/// A request under construction. Await it to send it.
pub struct TestRequest<'a> {
    client: &'a TestClient,
    method: Method,
    uri: String,
    headers: HeaderMap,
    body: Vec<u8>,
    peer_addr: Option<SocketAddr>,
    follow_redirects: bool,
    auth_user: Option<AuthUser>,
    clock: Option<TestClock>,
    save_cookies: bool,
}

impl std::fmt::Debug for TestRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestRequest")
            .field("method", &self.method)
            .field("uri", &self.uri)
            .field("headers", &self.headers)
            .field("body_len", &self.body.len())
            .field("peer_addr", &self.peer_addr)
            .field("follow_redirects", &self.follow_redirects)
            .field("auth_user", &self.auth_user)
            .field("clock", &self.clock)
            .field("save_cookies", &self.save_cookies)
            .finish()
    }
}

/// Builder for a `multipart/form-data` request body.
#[derive(Debug, Clone)]
pub struct MultipartForm {
    boundary: String,
    body: Vec<u8>,
}

impl Default for MultipartForm {
    fn default() -> Self {
        Self::new()
    }
}

impl MultipartForm {
    /// Creates an empty form with a unique boundary.
    pub fn new() -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            boundary: format!("----rume-test-{}-{n}", std::process::id()),
            body: Vec::new(),
        }
    }

    /// Appends a text field.
    pub fn field(mut self, name: &str, value: impl AsRef<str>) -> Self {
        let part = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n",
            boundary = self.boundary,
        );
        self.body.extend_from_slice(part.as_bytes());
        self.body.extend_from_slice(value.as_ref().as_bytes());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// Appends a file field.
    pub fn file(
        mut self,
        name: &str,
        filename: &str,
        content_type: &str,
        data: impl Into<Vec<u8>>,
    ) -> Self {
        let part = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n",
            boundary = self.boundary,
        );
        self.body.extend_from_slice(part.as_bytes());
        self.body.extend_from_slice(&data.into());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// Terminates the form, returning `(content-type, body)`.
    pub fn finish(mut self) -> (String, Vec<u8>) {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (
            format!("multipart/form-data; boundary={}", self.boundary),
            self.body,
        )
    }
}

impl<'a> TestRequest<'a> {
    /// Adds one header. Invalid names or values panic with the offending input.
    pub fn header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        let name =
            HeaderName::try_from(name).unwrap_or_else(|_| panic!("invalid header name '{name}'"));
        let value = value.as_ref();
        let value = HeaderValue::try_from(value)
            .unwrap_or_else(|_| panic!("invalid header value for '{name}': {value:?}"));
        self.headers.insert(name, value);
        self
    }

    /// Appends one header value, preserving existing values for the same name.
    pub fn append_header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        let name =
            HeaderName::try_from(name).unwrap_or_else(|_| panic!("invalid header name '{name}'"));
        let value = value.as_ref();
        let value = HeaderValue::try_from(value)
            .unwrap_or_else(|_| panic!("invalid header value for '{name}': {value:?}"));
        self.headers.append(name, value);
        self
    }

    /// Replaces all headers.
    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    /// Appends `value` as a URL-encoded query string to the request URI.
    pub fn query<T: Serialize>(mut self, value: &T) -> Self {
        let encoded = serde_urlencoded::to_string(value).expect("serialize query string");
        if encoded.is_empty() {
            return self;
        }
        let separator = if self.uri.contains('?') { '&' } else { '?' };
        self.uri = format!("{}{separator}{encoded}", self.uri);
        self
    }

    /// Sets a JSON body and `content-type: application/json`.
    pub fn json<T: Serialize>(mut self, value: T) -> Self {
        self.body = serde_json::to_vec(&value).expect("serialize JSON request body");
        self.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        self
    }

    /// Sets a URL-encoded form body.
    pub fn form<T: Serialize>(mut self, value: T) -> Self {
        self.body = serde_urlencoded::to_string(value)
            .expect("serialize form request body")
            .into_bytes();
        self.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        self
    }

    /// Sets a `multipart/form-data` body.
    pub fn multipart(mut self, form: MultipartForm) -> Self {
        let (content_type, body) = form.finish();
        self.body = body;
        self.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_str(&content_type).expect("valid multipart content type"),
        );
        self
    }

    /// Persists cookies from this request/response exchange for later requests.
    pub fn save_cookies(mut self, enabled: bool) -> Self {
        self.save_cookies = enabled;
        self
    }

    /// Sets a raw body.
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// Sets `authorization: Bearer <token>`.
    pub fn token(self, token: &str) -> Self {
        self.header(AUTHORIZATION.as_str(), format!("Bearer {token}"))
    }

    /// Appends a cookie to the `cookie` header.
    pub fn cookie(self, name: &str, value: &str) -> Self {
        let pair = format!("{name}={value}");
        let combined = match self
            .headers
            .get(COOKIE)
            .and_then(|existing| existing.to_str().ok())
        {
            Some(existing) if !existing.is_empty() => format!("{existing}; {pair}"),
            _ => pair,
        };
        self.header(COOKIE.as_str(), combined)
    }

    /// Sets the `referer` header (used by redirect-back assertions).
    pub fn from(self, referer: &str) -> Self {
        self.header(REFERER.as_str(), referer)
    }

    /// Injects an authenticated user into the request extensions.
    ///
    /// This mirrors what the authentication middleware does for an in-memory
    /// request; TCP transports cannot carry extensions and need real
    /// credentials instead.
    pub fn acting_as(mut self, user: AuthUser) -> Self {
        self.auth_user = Some(user);
        self
    }

    /// Saves a session for `user` in `store` and attaches its cookie.
    pub async fn acting_with_session(self, store: &dyn SessionStore, user: AuthUser) -> Self {
        let cookie = crate::auth::session_cookie(store, &user, 3600).await;
        self.acting_as(user).cookie("rume_session", &cookie)
    }

    /// Issues an API key with `scopes` in `store` and attaches it as `x-api-key`.
    pub async fn acting_with_api_key(self, store: &dyn ApiKeyStore, scopes: &[&str]) -> Self {
        let user = AuthUser::new("test-user");
        let key = crate::auth::api_key(store, &user, scopes).await;
        self.acting_as(user).header("x-api-key", key)
    }

    /// Sets the `x-tenant-id` header.
    pub fn tenant(self, id: impl Into<String>) -> Self {
        self.header("x-tenant-id", id.into())
    }

    /// Attaches a matching double-submit CSRF cookie and header.
    pub fn with_csrf(self) -> Self {
        const TOKEN: &str = "test-csrf-token";
        self.cookie("csrf_token", TOKEN)
            .header("x-csrf-token", TOKEN)
    }

    /// Runs the request with `clock` scoped as the task-local clock.
    pub fn at(mut self, clock: TestClock) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Attaches a simulated peer address as `ConnectInfo`.
    pub fn with_ip(self, ip: impl Into<IpAddr>) -> Self {
        self.with_peer_addr(SocketAddr::new(ip.into(), 0))
    }

    /// Attaches a simulated peer socket address as `ConnectInfo`.
    pub fn with_peer_addr(mut self, addr: SocketAddr) -> Self {
        self.peer_addr = Some(addr);
        self
    }

    /// Follows up to five redirects, switching to `GET` for 301/302/303.
    pub fn follow_redirects(mut self) -> Self {
        self.follow_redirects = true;
        self
    }

    /// Sends the request and returns the response.
    pub async fn send(self) -> TestResponse {
        let clock = self.clock.clone();
        match clock {
            Some(clock) => {
                rume_foundation::time::scope(std::sync::Arc::new(clock), self.send_inner()).await
            }
            None => self.send_inner().await,
        }
    }

    async fn send_inner(self) -> TestResponse {
        let mut method = self.method.clone();
        let mut uri = self.uri.clone();
        let mut headers = self.headers.clone();
        let mut body = self.body.clone();
        let mut send_cookies = true;

        let mut hop_headers = headers.clone();
        if send_cookies {
            self.merge_cookies(&mut hop_headers);
        }
        let mut response = self
            .send_once(method.clone(), uri.clone(), hop_headers, body.clone())
            .await;
        if send_cookies {
            self.store_cookies(&response);
        }

        if self.follow_redirects {
            let mut redirects = 0;
            while response.status().is_redirection() && redirects < MAX_REDIRECTS {
                let Some(location) = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
                else {
                    break;
                };

                if is_cross_origin(&uri, &location) {
                    // Why: credentials scoped to the previous origin must never
                    // follow a redirect to another one.
                    headers.remove(AUTHORIZATION);
                    headers.remove(COOKIE);
                    send_cookies = false;
                }

                if matches!(
                    response.status(),
                    StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER
                ) && method != Method::HEAD
                {
                    // Why: 301/302/303 downgrade to GET; a GET with the original
                    // body and content-type is malformed.
                    method = Method::GET;
                    body.clear();
                    headers.remove(CONTENT_TYPE);
                    headers.remove(axum::http::header::CONTENT_LENGTH);
                }

                uri = location;
                let mut hop_headers = headers.clone();
                if send_cookies {
                    self.merge_cookies(&mut hop_headers);
                }
                response = self
                    .send_once(method.clone(), uri.clone(), hop_headers, body.clone())
                    .await;
                if send_cookies {
                    self.store_cookies(&response);
                }
                redirects += 1;
            }
        }

        response
    }

    async fn send_once(
        &self,
        method: Method,
        uri: String,
        headers: HeaderMap,
        body: Vec<u8>,
    ) -> TestResponse {
        match &self.client.transport {
            Transport::InMemory(app) => {
                let mut builder = Request::builder().method(method).uri(&uri);
                for (name, value) in &headers {
                    builder = builder.header(name.clone(), value.clone());
                }

                let mut request = builder
                    .body(Body::from(body))
                    .unwrap_or_else(|err| panic!("failed to build request for {uri}: {err}"));

                if let Some(addr) = self.peer_addr {
                    request.extensions_mut().insert(ConnectInfo(addr));
                }
                if let Some(user) = &self.auth_user {
                    request.extensions_mut().insert(user.clone());
                }

                TestResponse::from_response(app.request(request).await).await
            }
            Transport::Tcp(tcp) => {
                let url = if uri.starts_with("http://") || uri.starts_with("https://") {
                    uri
                } else if uri.starts_with('/') {
                    format!("{}{uri}", tcp.base_url)
                } else {
                    format!("{}/{}", tcp.base_url, uri)
                };
                let mut builder = tcp.client.request(method, &url);
                for (name, value) in &headers {
                    builder = builder.header(name.clone(), value.clone());
                }
                let request = if body.is_empty() {
                    builder.build()
                } else {
                    builder.body(reqwest::Body::from(body)).build()
                }
                .unwrap_or_else(|err| panic!("failed to build TCP request for {url}: {err}"));
                let response = tcp
                    .client
                    .execute(request)
                    .await
                    .unwrap_or_else(|err| panic!("TCP request to {url} failed: {err}"));
                crate::server::TestServer::from_reqwest_response(response)
                    .await
                    .unwrap_or_else(|err| panic!("failed to read TCP response from {url}: {err}"))
            }
        }
    }

    fn merge_cookies(&self, headers: &mut HeaderMap) {
        let jar = self
            .client
            .cookies
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if jar.is_empty() {
            return;
        }
        let stored = jar
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        let combined = match headers.get(COOKIE).and_then(|value| value.to_str().ok()) {
            Some(existing) if !existing.is_empty() => format!("{existing}; {stored}"),
            _ => stored,
        };
        if let Ok(value) = HeaderValue::from_str(&combined) {
            headers.insert(COOKIE, value);
        }
    }

    fn store_cookies(&self, response: &TestResponse) {
        if !self.save_cookies {
            return;
        }
        let mut jar = self
            .client
            .cookies
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for cookie in response
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
        {
            let pair = cookie.split(';').next().unwrap_or_default();
            if let Some((name, value)) = pair.split_once('=') {
                jar.insert(name.trim().to_owned(), value.trim().to_owned());
            }
        }
    }
}

/// Returns the `scheme://authority` origin of an absolute URI, if any.
fn origin(uri: &str) -> Option<&str> {
    uri.split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(rest))
}

/// True when a redirect leaves the current origin (or when the current URI is
/// relative and the target is absolute, which cannot be proven same-origin).
fn is_cross_origin(current: &str, next: &str) -> bool {
    match (origin(current), origin(next)) {
        (Some(current), Some(next)) => current != next,
        (None, Some(_)) => true,
        _ => false,
    }
}

/// One parsed `text/event-stream` event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` name.
    pub event: Option<String>,
    /// `id:` value.
    pub id: Option<String>,
    /// Joined `data:` lines.
    pub data: String,
    /// `retry:` hint in milliseconds.
    pub retry: Option<u64>,
}

/// Incremental `text/event-stream` parser for SSE tests.
#[derive(Debug, Clone, Default)]
pub struct TestEventStream {
    buffer: String,
}

impl TestEventStream {
    /// Creates an empty parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a chunk and returns every event completed by it.
    pub fn feed(&mut self, chunk: impl AsRef<[u8]>) -> Vec<SseEvent> {
        self.buffer
            .push_str(&String::from_utf8_lossy(chunk.as_ref()));
        let mut events = Vec::new();
        while let Some(end) = event_boundary(&self.buffer) {
            let block: String = self.buffer.drain(..end).collect();
            // Drop the blank separator line.
            let rest = self.buffer.trim_start_matches(['\r', '\n']);
            let skipped = self.buffer.len() - rest.len();
            self.buffer.drain(..skipped);
            if let Some(event) = parse_sse_block(&block) {
                events.push(event);
            }
        }
        events
    }

    /// Returns any final event when the stream ends without a trailing blank line.
    pub fn finish(mut self) -> Vec<SseEvent> {
        if self.buffer.trim().is_empty() {
            return Vec::new();
        }
        let block = std::mem::take(&mut self.buffer);
        parse_sse_block(&block).into_iter().collect()
    }
}

fn event_boundary(buffer: &str) -> Option<usize> {
    buffer.find("\n\n").or_else(|| buffer.find("\r\n\r\n"))
}

fn parse_sse_block(block: &str) -> Option<SseEvent> {
    let mut event = SseEvent::default();
    let mut has_field = false;
    for line in block.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                if !event.data.is_empty() {
                    event.data.push('\n');
                }
                event.data.push_str(value);
                has_field = true;
            }
            "event" => {
                event.event = Some(value.to_owned());
                has_field = true;
            }
            "id" => {
                event.id = Some(value.to_owned());
                has_field = true;
            }
            "retry" => {
                event.retry = value.parse().ok();
                has_field = true;
            }
            _ => {}
        }
    }
    has_field.then_some(event)
}

impl<'a> IntoFuture for TestRequest<'a> {
    type Output = TestResponse;
    type IntoFuture = Pin<Box<dyn Future<Output = TestResponse> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use axum::Json;
    use axum::extract::{ConnectInfo, Request};
    use axum::routing::{get, post};
    use serde_json::json;

    use super::*;

    async fn echo(request: Request) -> Json<serde_json::Value> {
        let method = request.method().to_string();
        let authorization = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let cookie = request
            .headers()
            .get(COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let referer = request
            .headers()
            .get(REFERER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let content_type = request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = axum::body::to_bytes(request.into_body(), 1024)
            .await
            .expect("body");
        Json(json!({
            "method": method,
            "authorization": authorization,
            "cookie": cookie,
            "referer": referer,
            "content_type": content_type,
            "body": String::from_utf8_lossy(&body),
        }))
    }

    async fn peer(ConnectInfo(addr): ConnectInfo<SocketAddr>) -> String {
        addr.ip().to_string()
    }

    #[tokio::test]
    async fn builder_sets_method_headers_and_json_body() {
        let app = TestApp::new(
            axum::Router::new()
                .route("/echo", post(echo))
                .route("/peer", get(peer)),
        );

        app.client()
            .post("/echo")
            .json(json!({ "a": 1 }))
            .token("tok")
            .cookie("sid", "1")
            .from("/previous")
            .await
            .assert_ok()
            .assert_json(json!({
                "method": "POST",
                "authorization": "Bearer tok",
                "cookie": "sid=1",
                "referer": "/previous",
                "content_type": "application/json",
                "body": "{\"a\":1}",
            }));

        app.client()
            .post("/echo")
            .form([("a", "1"), ("b", "two")])
            .await
            .assert_ok()
            .assert_json(json!({
                "content_type": "application/x-www-form-urlencoded",
                "body": "a=1&b=two",
            }));

        app.client()
            .get("/peer")
            .with_ip(Ipv4Addr::new(203, 0, 113, 7))
            .await
            .assert_ok()
            .assert_text_equals("203.0.113.7");
    }

    #[tokio::test]
    async fn multipart_and_cookie_jar_round_trip() {
        let app = TestApp::new(
            axum::Router::new()
                .route(
                    "/set",
                    get(|| async {
                        (
                            [(axum::http::header::SET_COOKIE, "sid=abc; Path=/; HttpOnly")],
                            "ok",
                        )
                    }),
                )
                .route("/echo", get(echo).post(echo)),
        );

        let client = app.client().save_cookies(true);
        client.get("/set").await.assert_ok();

        client
            .post("/echo")
            .multipart(MultipartForm::new().field("name", "Taylor").file(
                "avatar",
                "a.txt",
                "text/plain",
                b"hi".to_vec(),
            ))
            .await
            .assert_ok()
            .assert_see("Taylor")
            .assert_see("a.txt")
            // The cookie set by the previous request is replayed.
            .assert_see("sid=abc");
    }

    #[test]
    fn sse_parser_handles_chunking_and_multiline_data() {
        let mut stream = TestEventStream::new();
        let events = stream.feed("event: tick\ndata: 1\ndata: 2\n\nid: 7\ndata: par");
        assert_eq!(
            events,
            vec![SseEvent {
                event: Some("tick".into()),
                id: None,
                data: "1\n2".into(),
                retry: None,
            }]
        );

        let events = stream.feed("tial\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id.as_deref(), Some("7"));
        assert_eq!(events[0].data, "partial");
    }

    #[tokio::test]
    async fn graphql_helper_posts_query_and_asserts_no_errors() {
        let app = TestApp::new(axum::Router::new().route(
            "/graphql",
            post(|Json(body): Json<serde_json::Value>| async move {
                Json(json!({ "data": { "echo": body["query"] } }))
            }),
        ));

        app.client()
            .graphql("{ ping }", json!({ "x": 1 }))
            .await
            .assert_ok()
            .assert_graphql_no_errors()
            .assert_json_pointer("/data/echo", "{ ping }");
    }

    #[tokio::test]
    async fn redirect_downgrade_drops_body_and_cross_origin_credentials() {
        let app = TestApp::new(
            axum::Router::new()
                .route(
                    "/start",
                    post(|| async {
                        (StatusCode::FOUND, [(LOCATION, "http://other.example/echo")])
                    }),
                )
                .route("/echo", get(echo).post(echo)),
        );

        app.client()
            .post("/start")
            .json(json!({ "a": 1 }))
            .token("tok")
            .cookie("sid", "1")
            .follow_redirects()
            .await
            .assert_ok()
            .assert_json(json!({
                "method": "GET",
                "authorization": "",
                "cookie": "",
                "content_type": "",
                "body": "",
            }));
    }
}
