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

use std::future::{Future, IntoFuture};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, LOCATION, REFERER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use serde::Serialize;

use rume_foundation::time::TestClock;
use rume_security::auth::identity::AuthUser;

use crate::app::{TestApp, TestResponse};

const MAX_REDIRECTS: usize = 5;

/// A reusable request factory bound to a [`TestApp`].
#[derive(Clone, Debug)]
pub struct TestClient<'a> {
    app: &'a TestApp,
}

impl<'a> TestClient<'a> {
    pub(crate) fn new(app: &'a TestApp) -> Self {
        Self { app }
    }

    /// Begins a `GET` request.
    pub fn get(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::GET, uri)
    }

    /// Begins a `POST` request.
    pub fn post(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::POST, uri)
    }

    /// Begins a `PUT` request.
    pub fn put(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::PUT, uri)
    }

    /// Begins a `PATCH` request.
    pub fn patch(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::PATCH, uri)
    }

    /// Begins a `DELETE` request.
    pub fn delete(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::DELETE, uri)
    }

    /// Begins a `HEAD` request.
    pub fn head(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::HEAD, uri)
    }

    /// Begins an `OPTIONS` request.
    pub fn options(&self, uri: impl Into<String>) -> TestRequest<'a> {
        self.request(Method::OPTIONS, uri)
    }

    /// Begins a request with an arbitrary method.
    pub fn request(&self, method: Method, uri: impl Into<String>) -> TestRequest<'a> {
        TestRequest {
            app: self.app,
            method,
            uri: uri.into(),
            headers: HeaderMap::new(),
            body: Vec::new(),
            peer_addr: None,
            follow_redirects: false,
            auth_user: None,
            clock: None,
        }
    }
}

impl TestApp {
    /// Returns a reusable [`TestClient`] for fluent requests.
    pub fn client(&self) -> TestClient<'_> {
        TestClient::new(self)
    }
}

/// A request under construction. Await it to send it.
pub struct TestRequest<'a> {
    app: &'a TestApp,
    method: Method,
    uri: String,
    headers: HeaderMap,
    body: Vec<u8>,
    peer_addr: Option<SocketAddr>,
    follow_redirects: bool,
    auth_user: Option<AuthUser>,
    clock: Option<TestClock>,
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
            .finish()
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
        let mut response = self
            .send_once(method.clone(), uri.clone(), headers.clone(), body.clone())
            .await;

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
                response = self
                    .send_once(method.clone(), uri.clone(), headers.clone(), body.clone())
                    .await;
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

        TestResponse::from_response(self.app.request(request).await).await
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
