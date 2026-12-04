use std::time::Duration;

use axum::http::HeaderName;

/// Configuration for [`HttpCacheLayer`](super::HttpCacheLayer).
///
/// ```
/// use rume_http::http_cache::HttpCacheConfig;
///
/// let config = HttpCacheConfig::default();
/// assert_eq!(config.ttl, std::time::Duration::from_secs(60));
/// ```
#[derive(Debug, Clone)]
pub struct HttpCacheConfig {
    /// Time-to-live for cached responses in the backend.
    pub ttl: Duration,
    /// Optional `Cache-Control` header value applied to cacheable responses.
    pub cache_control: Option<String>,
    /// Whether generated `ETag`s are weak (`W/"..."`) instead of strong (`"..."`).
    pub weak_etags: bool,
    /// Request header names included in the cache key and emitted in `Vary`.
    pub vary_headers: Vec<HeaderName>,
    /// Whether requests carrying `Authorization` or `Cookie` may read/write the cache.
    pub cache_authenticated: bool,
}

impl Default for HttpCacheConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(60),
            cache_control: Some("public, max-age=60".to_string()),
            weak_etags: false,
            vary_headers: Vec::new(),
            cache_authenticated: false,
        }
    }
}

impl HttpCacheConfig {
    /// Creates a new [`HttpCacheConfig`] with default settings (60s TTL).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the cache backend TTL.
    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Sets the `Cache-Control` header value.
    pub fn with_cache_control(mut self, value: impl Into<String>) -> Self {
        self.cache_control = Some(value.into());
        self
    }

    /// Disables automatic `Cache-Control` header injection.
    pub fn without_cache_control(mut self) -> Self {
        self.cache_control = None;
        self
    }

    /// Enables or disables weak `ETag` generation (`W/"..."`).
    pub fn with_weak_etags(mut self, weak: bool) -> Self {
        self.weak_etags = weak;
        self
    }

    /// Sets request headers that vary the cache key and `Vary` response header.
    pub fn with_vary_headers(mut self, headers: Vec<HeaderName>) -> Self {
        self.vary_headers = headers;
        self
    }

    /// Opts in to caching requests carrying `Authorization` or `Cookie` headers.
    pub fn with_cache_authenticated(mut self, allow: bool) -> Self {
        self.cache_authenticated = allow;
        self
    }
}
