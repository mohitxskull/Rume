use axum::body::Body;
use axum::http::header;
use futures_util::StreamExt;

/// Maximum response body size buffered for caching / ETag hashing (8 MiB).
pub(super) const MAX_CACHEABLE_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Response body classification produced by [`buffer_or_passthrough_body`].
pub(super) enum BufferedBody {
    /// Entire body fit within `max_bytes`.
    Complete(axum::body::Bytes),
    /// Body exceeded `max_bytes` (via `Content-Length` or while streaming) and must be
    /// passed through as a streaming body without caching or ETag hashing.
    Passthrough(Body),
    /// Upstream body stream errored while buffering before response headers were sent.
    StreamError,
}

/// Buffers a response body up to `max_bytes`, switching seamlessly to streaming pass-through
/// if the body exceeds `max_bytes`.
///
/// Why: never turn a valid >`max_bytes` response into `500`, and never swallow a mid-stream
/// `Err(e)` into a truncated `200 OK`: errors before pass-through yield `StreamError` (`500`),
/// while errors after pass-through begins propagate inside `Body::from_stream`.
pub(super) async fn buffer_or_passthrough_body(
    headers: &axum::http::HeaderMap,
    body: Body,
    max_bytes: usize,
    head_only: bool,
) -> BufferedBody {
    let content_length_too_large = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|len| len > max_bytes);
    if content_length_too_large {
        return BufferedBody::Passthrough(if head_only { Body::empty() } else { body });
    }

    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(next) = stream.next().await {
        match next {
            Ok(chunk) => {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    let out_body = if head_only {
                        Body::empty()
                    } else {
                        let prefix = futures_util::stream::iter(
                            (!buf.is_empty())
                                .then(|| Ok(axum::body::Bytes::from(buf)))
                                .into_iter()
                                .chain(std::iter::once(Ok(chunk))),
                        );
                        Body::from_stream(prefix.chain(stream))
                    };
                    return BufferedBody::Passthrough(out_body);
                }
                buf.extend_from_slice(&chunk);
            }
            Err(_) => {
                return BufferedBody::StreamError;
            }
        }
    }

    BufferedBody::Complete(axum::body::Bytes::from(buf))
}
