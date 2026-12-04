use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tower::{Layer, Service};

use super::body::{BufferedBody, MAX_CACHEABLE_BODY_BYTES, buffer_or_passthrough_body};
use super::etag::{compute_etag, etag_matches_weak};
use super::headers::joined_header_values;
use super::response::NOT_MODIFIED_PRESERVED_HEADERS;

/// Stateless Tower layer for `ETag` computation and `If-None-Match` (`304 Not Modified`)
/// on `GET`/`HEAD` responses when backend response caching is not needed.
#[derive(Debug, Clone, Default)]
pub struct ConditionalRequestLayer {
    weak_etags: bool,
}

impl ConditionalRequestLayer {
    /// Creates a [`ConditionalRequestLayer`] emitting strong `ETag`s.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures weak vs. strong `ETag` generation.
    pub fn with_weak_etags(mut self, weak: bool) -> Self {
        self.weak_etags = weak;
        self
    }
}

impl<S> Layer<S> for ConditionalRequestLayer {
    type Service = ConditionalRequestService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ConditionalRequestService {
            inner,
            weak_etags: self.weak_etags,
        }
    }
}

/// Tower service produced by [`ConditionalRequestLayer`].
#[derive(Clone)]
pub struct ConditionalRequestService<S> {
    inner: S,
    weak_etags: bool,
}

impl<S> Service<Request<Body>> for ConditionalRequestService<S>
where
    S: Service<Request<Body>> + Clone + Send + 'static,
    S::Response: IntoResponse,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let mut inner = self.inner.clone();
        std::mem::swap(&mut self.inner, &mut inner);
        let weak_etags = self.weak_etags;

        Box::pin(async move {
            let method = req.method().clone();
            if method != Method::GET && method != Method::HEAD {
                return Ok(inner.call(req).await?.into_response());
            }

            let if_none_match = joined_header_values(req.headers(), &header::IF_NONE_MATCH);
            let res = inner.call(req).await?.into_response();
            if res.status() != StatusCode::OK {
                return Ok(res);
            }

            let (mut parts, body) = res.into_parts();
            let bytes = match buffer_or_passthrough_body(
                &parts.headers,
                body,
                MAX_CACHEABLE_BODY_BYTES,
                method == Method::HEAD,
            )
            .await
            {
                BufferedBody::Complete(bytes) => bytes,
                BufferedBody::Passthrough(out_body) => {
                    return Ok(Response::from_parts(parts, out_body));
                }
                BufferedBody::StreamError => {
                    return Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
            };

            let etag = parts
                .headers
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string)
                .or_else(|| (method != Method::HEAD).then(|| compute_etag(&bytes, weak_etags)));

            if let Some(ref inm) = if_none_match
                && let Some(ref etag_val) = etag
                && etag_matches_weak(inm, etag_val)
            {
                let mut res = StatusCode::NOT_MODIFIED.into_response();
                for name in &NOT_MODIFIED_PRESERVED_HEADERS {
                    for val in parts.headers.get_all(name) {
                        res.headers_mut().append(name.clone(), val.clone());
                    }
                }
                if let Ok(val) = HeaderValue::from_str(etag_val) {
                    res.headers_mut().insert(header::ETAG, val);
                }
                return Ok(res);
            }

            if let Some(ref etag_val) = etag
                && let Ok(val) = HeaderValue::from_str(etag_val)
            {
                parts.headers.insert(header::ETAG, val);
            }
            let out_body = if method == Method::HEAD {
                Body::empty()
            } else {
                Body::from(bytes)
            };
            Ok(Response::from_parts(parts, out_body))
        })
    }
}
