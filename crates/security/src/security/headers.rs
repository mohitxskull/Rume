//! Security headers middleware injecting standard HTTP defenses.

use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::header::{
    CONTENT_SECURITY_POLICY, HeaderName, HeaderValue, STRICT_TRANSPORT_SECURITY,
};
use axum::http::{Request, Response};
use tower::{Layer, Service};

const X_FRAME_OPTIONS: &str = "x-frame-options";
const X_CONTENT_TYPE_OPTIONS: &str = "x-content-type-options";
const REFERRER_POLICY: &str = "referrer-policy";
const PERMISSIONS_POLICY: &str = "permissions-policy";
const X_XSS_PROTECTION: &str = "x-xss-protection";

/// How the layer decides whether a request arrived over TLS.
///
/// Replaces the former `native_tls` / `trust_proxy_headers` / `trust_all_proxies` /
/// `trusted_proxies` boolean matrix, whose combinations were easy to misconfigure.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TlsDetection {
    /// Use the request URI scheme only (default).
    #[default]
    RequestScheme,
    /// TLS is terminated in-process, so every request is treated as HTTPS.
    Native,
    /// Trust `x-forwarded-proto` / `Forwarded` from any peer (explicit opt-in).
    TrustAnyProxy,
    /// Trust forwarded proto headers only when the peer address is in this list.
    TrustedProxies(Vec<std::net::IpAddr>),
}

impl TlsDetection {
    fn is_https(
        &self,
        scheme_is_https: bool,
        client_ip: Option<std::net::IpAddr>,
        headers: &axum::http::HeaderMap,
    ) -> bool {
        if scheme_is_https {
            return true;
        }
        match self {
            Self::RequestScheme => false,
            Self::Native => true,
            Self::TrustAnyProxy => forwarded_headers_indicate_https(headers),
            Self::TrustedProxies(proxies) => {
                client_ip.is_some_and(|ip| proxies.contains(&ip))
                    && forwarded_headers_indicate_https(headers)
            }
        }
    }
}

/// Whether HSTS is gated on TLS detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HstsPolicy {
    /// Inject HSTS only when [`TlsDetection`] reports HTTPS (default).
    #[default]
    RequireTls,
    /// Always inject HSTS (explicit opt-out of the TLS requirement).
    Always,
}

/// Configuration for HTTP security response headers.
///
/// Header values are validated into [`HeaderValue`]s when set and kept private,
/// so an invalid or unparsed value cannot be injected later.
#[derive(Debug, Clone)]
pub struct SecurityHeadersConfig {
    content_security_policy: Option<HeaderValue>,
    x_frame_options: Option<HeaderValue>,
    x_content_type_options: Option<HeaderValue>,
    strict_transport_security: Option<HeaderValue>,
    referrer_policy: Option<HeaderValue>,
    permissions_policy: Option<HeaderValue>,
    x_xss_protection: Option<HeaderValue>,
    custom_headers: Vec<(HeaderName, HeaderValue)>,
    hsts_policy: HstsPolicy,
    tls_detection: TlsDetection,
}

impl Default for SecurityHeadersConfig {
    fn default() -> Self {
        Self {
            content_security_policy: Some(HeaderValue::from_static("default-src 'self'")),
            x_frame_options: Some(HeaderValue::from_static("DENY")),
            x_content_type_options: Some(HeaderValue::from_static("nosniff")),
            strict_transport_security: Some(HeaderValue::from_static(
                "max-age=31536000; includeSubDomains",
            )),
            referrer_policy: Some(HeaderValue::from_static("strict-origin-when-cross-origin")),
            permissions_policy: Some(HeaderValue::from_static(
                "geolocation=(), camera=(), microphone=()",
            )),
            x_xss_protection: Some(HeaderValue::from_static("0")),
            custom_headers: Vec::new(),
            hsts_policy: HstsPolicy::RequireTls,
            tls_detection: TlsDetection::RequestScheme,
        }
    }
}

/// Error returned when a security header name or value is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityHeaderError {
    /// The header name is not a valid HTTP token.
    InvalidName(String),
    /// The header value contains invalid bytes (for example CR/LF).
    InvalidValue {
        /// Header name being configured.
        header: String,
        /// Parser diagnostics.
        detail: String,
    },
}

impl std::fmt::Display for SecurityHeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(name) => write!(f, "invalid security header name '{name}'"),
            Self::InvalidValue { header, detail } => {
                write!(f, "invalid value for security header '{header}': {detail}")
            }
        }
    }
}

impl std::error::Error for SecurityHeaderError {}

fn header_value(name: &str, value: &str) -> Result<HeaderValue, SecurityHeaderError> {
    HeaderValue::from_str(value).map_err(|err| SecurityHeaderError::InvalidValue {
        header: name.to_string(),
        detail: err.to_string(),
    })
}

fn apply_named(headers: &mut axum::http::HeaderMap, name: &'static str, opt: &Option<HeaderValue>) {
    if let Some(val) = opt
        && let Ok(header_name) = HeaderName::from_bytes(name.as_bytes())
        && !headers.contains_key(&header_name)
    {
        headers.insert(header_name, val.clone());
    }
}

impl SecurityHeadersConfig {
    /// Creates a default secure configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets Content-Security-Policy.
    pub fn with_csp(mut self, csp: impl Into<String>) -> Result<Self, SecurityHeaderError> {
        let csp: String = csp.into();
        self.content_security_policy = Some(header_value("content-security-policy", &csp)?);
        Ok(self)
    }

    /// Sets X-Frame-Options.
    pub fn with_frame_options(
        mut self,
        opt: impl Into<String>,
    ) -> Result<Self, SecurityHeaderError> {
        let opt: String = opt.into();
        self.x_frame_options = Some(header_value("x-frame-options", &opt)?);
        Ok(self)
    }

    /// Sets Strict-Transport-Security.
    pub fn with_hsts(mut self, hsts: impl Into<String>) -> Result<Self, SecurityHeaderError> {
        let hsts: String = hsts.into();
        self.strict_transport_security = Some(header_value("strict-transport-security", &hsts)?);
        Ok(self)
    }

    /// Configures whether HSTS injection requires HTTPS (default: `true`).
    pub fn with_hsts_require_tls(mut self, require: bool) -> Self {
        self.hsts_policy = if require {
            HstsPolicy::RequireTls
        } else {
            HstsPolicy::Always
        };
        self
    }

    /// Flags that native TLS is terminated in-process.
    pub fn with_native_tls(mut self, native: bool) -> Self {
        self.tls_detection = if native {
            TlsDetection::Native
        } else {
            TlsDetection::RequestScheme
        };
        self
    }

    /// Configures whether reverse proxy headers (`x-forwarded-proto`, `Forwarded`) are trusted.
    pub fn with_trust_proxy_headers(mut self, trust: bool) -> Self {
        if trust {
            if matches!(&self.tls_detection, TlsDetection::RequestScheme) {
                // Why: trusting proxy headers without a proxy list trusts nobody,
                // matching the old `trust_proxy_headers`-alone semantics.
                self.tls_detection = TlsDetection::TrustedProxies(Vec::new());
            }
        } else {
            self.tls_detection = TlsDetection::RequestScheme;
        }
        self
    }

    /// Explicitly opts in to trusting reverse proxy headers from any client IP address.
    pub fn with_trust_all_proxies(mut self, trust: bool) -> Self {
        if trust {
            self.tls_detection = TlsDetection::TrustAnyProxy;
        } else if matches!(&self.tls_detection, TlsDetection::TrustAnyProxy) {
            self.tls_detection = TlsDetection::TrustedProxies(Vec::new());
        }
        self
    }

    /// Adds a trusted reverse proxy IP address.
    pub fn with_trusted_proxy(mut self, ip: std::net::IpAddr) -> Self {
        let mut proxies = match self.tls_detection {
            TlsDetection::TrustedProxies(proxies) => proxies,
            _ => Vec::new(),
        };
        proxies.push(ip);
        self.tls_detection = TlsDetection::TrustedProxies(proxies);
        self
    }

    /// Sets the full list of trusted reverse proxy IP addresses.
    pub fn with_trusted_proxies(mut self, ips: Vec<std::net::IpAddr>) -> Self {
        self.tls_detection = TlsDetection::TrustedProxies(ips);
        self
    }

    /// Adds a custom header.
    pub fn with_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, SecurityHeaderError> {
        let name = name.into();
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| SecurityHeaderError::InvalidName(name.clone()))?;
        let value: String = value.into();
        let header_value = header_value(&name, &value)?;
        self.custom_headers.push((header_name, header_value));
        Ok(self)
    }
}

/// Tower Layer injecting security headers onto all outgoing responses.
#[derive(Debug, Clone, Default)]
pub struct SecurityHeadersLayer {
    config: Arc<SecurityHeadersConfig>,
}

impl SecurityHeadersLayer {
    /// Creates a security headers layer with default hardened settings.
    pub fn new() -> Self {
        Self {
            config: Arc::new(SecurityHeadersConfig::default()),
        }
    }

    /// Creates a security headers layer with custom configuration.
    pub fn with_config(config: SecurityHeadersConfig) -> Self {
        Self {
            config: Arc::new(config),
        }
    }
}

impl<S> Layer<S> for SecurityHeadersLayer {
    type Service = SecurityHeadersService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        SecurityHeadersService {
            inner,
            config: Arc::clone(&self.config),
        }
    }
}

/// Tower service that applies security headers to responses.
#[derive(Debug, Clone)]
pub struct SecurityHeadersService<S> {
    inner: S,
    config: Arc<SecurityHeadersConfig>,
}

impl<S> Service<Request<Body>> for SecurityHeadersService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let config = Arc::clone(&self.config);
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        let client_ip = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|ci| ci.0.ip());
        let is_https = config.tls_detection.is_https(
            req.uri().scheme() == Some(&axum::http::uri::Scheme::HTTPS),
            client_ip,
            req.headers(),
        );

        Box::pin(async move {
            let mut response = inner.call(req).await?;
            let headers = response.headers_mut();

            if let Some(csp) = &config.content_security_policy
                && !headers.contains_key(CONTENT_SECURITY_POLICY)
            {
                headers.insert(CONTENT_SECURITY_POLICY, csp.clone());
            }

            let hsts_enabled = match config.hsts_policy {
                HstsPolicy::Always => true,
                HstsPolicy::RequireTls => is_https,
            };
            if let Some(hsts) = &config.strict_transport_security
                && hsts_enabled
                && !headers.contains_key(STRICT_TRANSPORT_SECURITY)
            {
                headers.insert(STRICT_TRANSPORT_SECURITY, hsts.clone());
            }

            apply_named(headers, X_FRAME_OPTIONS, &config.x_frame_options);
            apply_named(
                headers,
                X_CONTENT_TYPE_OPTIONS,
                &config.x_content_type_options,
            );
            apply_named(headers, REFERRER_POLICY, &config.referrer_policy);
            apply_named(headers, PERMISSIONS_POLICY, &config.permissions_policy);
            apply_named(headers, X_XSS_PROTECTION, &config.x_xss_protection);

            for (header_name, val) in &config.custom_headers {
                if !headers.contains_key(header_name) {
                    headers.insert(header_name.clone(), val.clone());
                }
            }

            Ok(response)
        })
    }
}

/// Checks whether reverse-proxy `X-Forwarded-Proto` or RFC 7239 `Forwarded`
/// headers indicate HTTPS on the rightmost (closest trusted proxy) hop.
///
/// Why: per RFC 9110 §5.3, multiple header lines are folded in order so the
/// closest trusted proxy appends at the end; evaluating only the first header
/// or any hop (`.any(...)`) lets a client spoof `proto=https` in an earlier hop
/// or inside a quoted `Forwarded` parameter value (e.g. `host="a;proto=https"`).
fn forwarded_headers_indicate_https(headers: &axum::http::HeaderMap) -> bool {
    // 1. Check rightmost non-empty value across all `X-Forwarded-Proto` headers.
    let mut xfp_rightmost: Option<&str> = None;
    for val in headers.get_all("x-forwarded-proto") {
        if let Ok(s) = val.to_str() {
            for part in s.split(',') {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    xfp_rightmost = Some(trimmed);
                }
            }
        }
    }
    if xfp_rightmost.is_some_and(|p| p.eq_ignore_ascii_case("https")) {
        return true;
    }

    // 2. Check rightmost RFC 7239 `Forwarded` element across all `Forwarded` headers.
    let mut rightmost_element: Option<&str> = None;
    for val in headers.get_all("forwarded") {
        if let Ok(s) = val.to_str() {
            let Some(elements) = split_unquoted(s, ',') else {
                // Malformed (unclosed quote/escape): never trust it.
                return false;
            };
            for elem in elements {
                let trimmed = elem.trim();
                if !trimmed.is_empty() {
                    rightmost_element = Some(trimmed);
                }
            }
        }
    }
    if let Some(elem) = rightmost_element {
        let Some(params) = split_unquoted(elem, ';') else {
            return false;
        };
        for param in params {
            if let Some((k, raw_v)) = param.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case("proto")
            {
                let v = unquote_rfc7239(raw_v.trim());
                return v.eq_ignore_ascii_case("https");
            }
        }
    }

    false
}

/// Splits `input` by `delim` while ignoring delimiters inside double-quoted strings
/// (respecting `\"` and `\\` escapes per RFC 7239 / RFC 9110).
///
/// Returns `None` when the input ends inside a quote or an escape: the value is
/// malformed and must be treated as untrusted (fail closed) rather than
/// silently folded into the previous element.
fn split_unquoted(input: &str, delim: char) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;

    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == delim {
            parts.push(&input[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    if in_quotes || escaped {
        return None;
    }
    parts.push(&input[start..]);
    Some(parts)
}

fn unquote_rfc7239(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        raw.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::Service;

    #[tokio::test]
    async fn test_forwarded_parameter_parsing_and_proxy_trust() {
        use std::net::SocketAddr;
        use tower::Layer;

        let config = SecurityHeadersConfig::new().with_trusted_proxy("10.0.0.1".parse().unwrap());
        let mut service = SecurityHeadersLayer::with_config(config).layer(tower::service_fn(
            |_req: Request<Body>| async {
                Ok::<Response<Body>, std::convert::Infallible>(Response::new(Body::empty()))
            },
        ));

        // 1. Host with proto=https in host parameter must NOT trigger HSTS
        let mut req1 = Request::builder()
            .header("forwarded", "for=192.0.2.60;host=\"proto=https.evil.com\"")
            .body(Body::empty())
            .unwrap();
        req1.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [10, 0, 0, 1],
                1234,
            ))));

        let res1 = service.call(req1).await.unwrap();
        assert!(!res1.headers().contains_key("strict-transport-security"));

        // 2. Untrusted proxy socket IP must not trigger HSTS
        let mut req2 = Request::builder()
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .unwrap();
        req2.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [192, 168, 1, 1],
                1234,
            ))));

        let res2 = service.call(req2).await.unwrap();
        assert!(!res2.headers().contains_key("strict-transport-security"));

        // 3. Trusted proxy socket IP with valid proto=https triggers HSTS
        let mut req3 = Request::builder()
            .header("forwarded", "for=192.0.2.60;proto=https")
            .body(Body::empty())
            .unwrap();
        req3.extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [10, 0, 0, 1],
                1234,
            ))));

        let res3 = service.call(req3).await.unwrap();
        assert!(res3.headers().contains_key("strict-transport-security"));
    }

    #[test]
    fn forwarded_header_parsing_respects_quotes_and_rightmost_hop() {
        let mut h1 = axum::http::HeaderMap::new();
        h1.append(
            "forwarded",
            HeaderValue::from_static(r#"for=192.0.2.60;host="a;proto=https""#),
        );
        assert!(
            !forwarded_headers_indicate_https(&h1),
            "proto=https inside quoted host parameter must not be treated as HTTPS"
        );

        let mut h2 = axum::http::HeaderMap::new();
        h2.append(
            "forwarded",
            HeaderValue::from_static("proto=https, for=10.0.0.1;proto=http"),
        );
        assert!(
            !forwarded_headers_indicate_https(&h2),
            "earlier hop proto=https must not override rightmost hop proto=http"
        );

        let mut h3 = axum::http::HeaderMap::new();
        h3.append("x-forwarded-proto", HeaderValue::from_static("https"));
        h3.append("x-forwarded-proto", HeaderValue::from_static("http"));
        assert!(
            !forwarded_headers_indicate_https(&h3),
            "rightmost X-Forwarded-Proto header wins"
        );

        let mut h4 = axum::http::HeaderMap::new();
        h4.append(
            "forwarded",
            HeaderValue::from_static("for=10.0.0.1;proto=http"),
        );
        h4.append(
            "forwarded",
            HeaderValue::from_static(r#"for=10.0.0.2;host="x,y";proto="https""#),
        );
        assert!(forwarded_headers_indicate_https(&h4));

        // An unclosed quote must fail closed instead of swallowing the
        // following elements into a spoofed `proto=https`.
        let mut h5 = axum::http::HeaderMap::new();
        h5.append(
            "forwarded",
            HeaderValue::from_static(r#"proto=https;host="x, for=10.0.0.1;proto=http"#),
        );
        assert!(!forwarded_headers_indicate_https(&h5));

        // An unclosed quote at the end is equally malformed.
        let mut h6 = axum::http::HeaderMap::new();
        h6.append(
            "forwarded",
            HeaderValue::from_static(r#"proto=https;host="x"#),
        );
        assert!(!forwarded_headers_indicate_https(&h6));
    }
}
