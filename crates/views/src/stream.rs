//! Streaming rendering and the axum response adapter.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use futures_util::{Stream, StreamExt};

use crate::component::{ComponentFuture, ViewError};
use crate::context::ViewContext;
use crate::fragment::{Fragment, FragmentKind};
use crate::html::Html;
use crate::view::View;

type PendingResult = (usize, Html, Option<ViewError>);

enum Segment {
    Ready(Html),
    Deferred,
}

/// The stream returned by [`View::render_stream`].
///
/// Chunks are emitted in declaration order: the shell first, then each body
/// fragment, then the closing tags. Errors from failed or timed-out suspense
/// boundaries are recorded on the stream (see [`ViewStream::errors`]) and the
/// boundary's fallback is emitted in place of its content.
pub struct ViewStream {
    shell: Option<Html>,
    suffix: Option<Html>,
    segments: Vec<Segment>,
    cursor: usize,
    pending: FuturesUnordered<BoxFuture<'static, PendingResult>>,
    buffer: BTreeMap<usize, Html>,
    errors: Vec<ViewError>,
}

impl ViewStream {
    /// Wraps a fully rendered document as a single-chunk stream.
    pub(crate) fn single(document: Html) -> Self {
        Self {
            shell: None,
            suffix: None,
            segments: vec![Segment::Ready(document)],
            cursor: 0,
            pending: FuturesUnordered::new(),
            buffer: BTreeMap::new(),
            errors: Vec::new(),
        }
    }

    /// Builds a streaming document from its shell, body fragments, and suffix.
    pub(crate) fn streaming(
        shell: Html,
        suffix: Html,
        fragments: Vec<Fragment>,
        ctx: &ViewContext,
    ) -> Self {
        let mut segments = Vec::with_capacity(fragments.len());
        let pending = FuturesUnordered::new();

        for (index, fragment) in fragments.into_iter().enumerate() {
            match fragment.kind {
                FragmentKind::Ready(html) => segments.push(Segment::Ready(html)),
                FragmentKind::Deferred {
                    fallback,
                    timeout,
                    factory,
                } => {
                    segments.push(Segment::Deferred);
                    pending.push(deferred_future(index, factory(ctx), fallback, timeout));
                }
            }
        }

        Self {
            shell: Some(shell),
            suffix: Some(suffix),
            segments,
            cursor: 0,
            pending,
            buffer: BTreeMap::new(),
            errors: Vec::new(),
        }
    }

    /// Errors recorded by suspense boundaries consumed so far.
    ///
    /// Each error corresponds to a boundary that emitted its fallback.
    pub fn errors(&self) -> &[ViewError] {
        &self.errors
    }

    /// Consumes the stream and returns its recorded errors.
    pub fn into_errors(self) -> Vec<ViewError> {
        self.errors
    }
}

fn deferred_future(
    index: usize,
    future: ComponentFuture,
    fallback: Html,
    timeout: Option<Duration>,
) -> BoxFuture<'static, PendingResult> {
    match timeout {
        Some(timeout) => Box::pin(async move {
            match tokio::time::timeout(timeout, future).await {
                Ok(Ok(html)) => (index, html, None),
                Ok(Err(error)) => (index, fallback, Some(error)),
                Err(_) => (index, fallback, Some(ViewError::timeout(timeout))),
            }
        }),
        None => Box::pin(async move {
            match future.await {
                Ok(html) => (index, html, None),
                Err(error) => (index, fallback, Some(error)),
            }
        }),
    }
}

impl Stream for ViewStream {
    type Item = Html;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Html>> {
        let this = self.get_mut();
        loop {
            if let Some(shell) = this.shell.take()
                && !shell.is_empty()
            {
                return Poll::Ready(Some(shell));
            }

            if this.cursor >= this.segments.len() {
                if let Some(suffix) = this.suffix.take()
                    && !suffix.is_empty()
                {
                    return Poll::Ready(Some(suffix));
                }
                return Poll::Ready(None);
            }

            match &this.segments[this.cursor] {
                Segment::Ready(html) => {
                    let html = html.clone();
                    this.cursor += 1;
                    if !html.is_empty() {
                        return Poll::Ready(Some(html));
                    }
                }
                Segment::Deferred => {
                    if let Some(html) = this.buffer.remove(&this.cursor) {
                        this.cursor += 1;
                        if !html.is_empty() {
                            return Poll::Ready(Some(html));
                        }
                        continue;
                    }

                    match this.pending.poll_next_unpin(cx) {
                        Poll::Ready(Some((index, html, error))) => {
                            if let Some(error) = error {
                                tracing::error!(
                                    %error,
                                    "view fragment failed; rendering its fallback"
                                );
                                this.errors.push(error);
                            }
                            this.buffer.insert(index, html);
                        }
                        Poll::Ready(None) => {
                            // Every deferred segment owns a future; treat an
                            // exhausted queue as an empty fragment instead of
                            // stalling the stream.
                            this.cursor += 1;
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
            }
        }
    }
}

/// An axum response adapter that streams a [`View`] as `text/html`.
///
/// The response body is streamed (chunked for HTTP/1.1) with
/// `text/html; charset=utf-8`.
///
/// ```
/// use rume_views::{Html, StreamingView, View, ViewContext};
///
/// let view = View::page("Hello").body(Html::raw("<p>Hello</p>"));
/// let _response = StreamingView::new(view, ViewContext::new());
/// ```
#[derive(Debug)]
pub struct StreamingView {
    view: View,
    context: ViewContext,
}

impl StreamingView {
    /// Creates a streaming response adapter for `view` and `context`.
    pub fn new(view: View, context: ViewContext) -> Self {
        Self { view, context }
    }

    /// Returns the wrapped view.
    pub fn view(&self) -> &View {
        &self.view
    }

    /// Returns the request context.
    pub fn context(&self) -> &ViewContext {
        &self.context
    }
}

impl IntoResponse for StreamingView {
    fn into_response(self) -> Response {
        let stream = self.view.render_stream(&self.context);
        let body =
            Body::from_stream(stream.map(|chunk| Ok::<String, Infallible>(chunk.into_string())));

        let mut response = body.into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        response
    }
}

impl View {
    /// Renders this view into a streaming `text/html` axum response.
    pub fn into_response(self, ctx: &ViewContext) -> Response {
        StreamingView::new(self, ctx.clone()).into_response()
    }
}
