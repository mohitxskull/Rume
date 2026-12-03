//! Streaming and suspense integration tests.
//!
//! No wall-clock sleeps: timeouts run under Tokio's paused clock, and
//! out-of-order resolution is driven by oneshot channels.

use std::time::Duration;

use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use futures_util::StreamExt;
use rume_views::{
    AsyncComponent, Fragment, Html, StreamingView, View, ViewContext, ViewError, ViewStream, html,
};
use tokio::sync::oneshot;

fn document(chunks: &[Html]) -> String {
    chunks.iter().map(Html::as_str).collect()
}

/// Polls the stream once without waiting: `None` means pending.
async fn poll_once(stream: &mut ViewStream) -> Option<Option<Html>> {
    tokio::time::timeout(Duration::ZERO, stream.next())
        .await
        .ok()
}

#[tokio::test(start_paused = true)]
async fn shell_flushes_before_a_slow_fragment() {
    let view = View::page("Slow")
        .body(Html::raw("<h1>Dashboard</h1>"))
        .suspense_with_timeout(
            Html::raw("<p>loading</p>"),
            std::future::pending::<Result<Html, ViewError>>(),
            Duration::from_secs(5),
        );

    let mut stream = view.render_stream(&ViewContext::new());

    let shell = stream.next().await.expect("shell chunk");
    assert!(shell.as_str().starts_with("<!DOCTYPE html>"));
    assert!(shell.as_str().contains("<title>Slow</title>"));
    assert!(shell.as_str().contains("<body>"));
    assert!(!shell.as_str().contains("loading"));

    let heading = stream.next().await.expect("ready body chunk");
    assert_eq!(heading.as_str(), "<h1>Dashboard</h1>");

    // Paused time advances deterministically to the boundary timeout.
    let fallback = stream.next().await.expect("fallback chunk");
    assert_eq!(fallback.as_str(), "<p>loading</p>");

    let suffix = stream.next().await.expect("suffix chunk");
    assert!(suffix.as_str().contains("</body>"));
    assert!(suffix.as_str().contains("</html>"));
    assert!(stream.next().await.is_none());

    assert!(matches!(stream.errors(), [ViewError::Timeout { .. }]));
}

#[tokio::test(start_paused = true)]
async fn timeout_emits_fallback_without_stopping_later_fragments() {
    let view = View::page("Resilient")
        .suspense_with_timeout(
            Html::raw("<p>fallback</p>"),
            std::future::pending::<Result<Html, ViewError>>(),
            Duration::from_millis(10),
        )
        .body(Html::raw("<p>after</p>"));

    let mut stream = view.render_stream(&ViewContext::new());
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk);
    }
    let doc = document(&chunks);

    assert!(doc.contains("<p>fallback</p>"));
    assert!(doc.contains("<p>after</p>"));
    assert!(doc.ends_with("</html>"));
    assert_eq!(stream.errors().len(), 1);
    assert!(matches!(
        stream.errors()[0],
        ViewError::Timeout { timeout } if timeout == Duration::from_millis(10)
    ));
}

#[tokio::test]
async fn successful_fragment_replaces_the_fallback() {
    let view = View::page("Fast").suspense(Html::raw("<p>loading</p>"), async {
        Ok(html! {
            crate = rume_views;
            <p>{ "real" }</p>
        })
    });

    let mut stream = view.render_stream(&ViewContext::new());
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk);
    }
    let doc = document(&chunks);

    assert!(doc.contains("<p>real</p>"));
    assert!(!doc.contains("loading"));
    assert!(stream.errors().is_empty());
}

#[tokio::test]
async fn failed_fragment_emits_fallback_and_records_error() {
    let view = View::page("Fail").suspense(Html::raw("<p>fallback</p>"), async {
        Err(ViewError::failed())
    });

    let mut stream = view.render_stream(&ViewContext::new());
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk);
    }
    let doc = document(&chunks);

    assert!(doc.contains("<p>fallback</p>"));
    assert_eq!(stream.errors(), &[ViewError::Failed]);
}

#[tokio::test]
async fn fragments_emit_in_declaration_order_when_later_resolves_first() {
    let (first_tx, first_rx) = oneshot::channel::<Html>();
    let (second_tx, second_rx) = oneshot::channel::<Html>();

    let view = View::page("Order")
        .body(Fragment::future(async move {
            first_rx.await.map_err(|_| ViewError::failed())
        }))
        .body(Fragment::future(async move {
            second_rx.await.map_err(|_| ViewError::failed())
        }));

    let mut stream = view.render_stream(&ViewContext::new());
    assert!(
        stream
            .next()
            .await
            .expect("shell")
            .as_str()
            .contains("<body>")
    );
    assert_eq!(poll_once(&mut stream).await, None, "both fragments pending");

    // The second fragment resolves first, but the stream must not emit it yet.
    second_tx.send(Html::raw("second")).expect("receiver alive");
    assert_eq!(
        poll_once(&mut stream).await,
        None,
        "resolved fragment is buffered behind the pending first fragment"
    );

    first_tx.send(Html::raw("first")).expect("receiver alive");
    assert_eq!(poll_once(&mut stream).await, Some(Some(Html::raw("first"))));
    assert_eq!(
        poll_once(&mut stream).await,
        Some(Some(Html::raw("second")))
    );

    let suffix = poll_once(&mut stream)
        .await
        .flatten()
        .expect("suffix chunk");
    assert!(suffix.as_str().contains("</html>"));
    assert_eq!(poll_once(&mut stream).await, Some(None));
}

#[tokio::test]
async fn async_fragment_output_keeps_escaping() {
    let payload = r#"<script>alert("x") & 'y'</script>"#;
    let view = View::page("Escape").body(Fragment::future(async move {
        Ok(html! {
            crate = rume_views;
            <p title=(payload)>{ payload }</p>
        })
    }));

    let chunks: Vec<Html> = view.render_stream(&ViewContext::new()).collect().await;
    let doc = document(&chunks);
    let escaped = "&lt;script&gt;alert(&quot;x&quot;) &amp; &#x27;y&#x27;&lt;/script&gt;";

    assert!(doc.contains(&format!("<p title=\"{escaped}\">{escaped}</p>")));
    assert!(!doc.contains("<script>"));
}

#[tokio::test]
async fn async_components_stream_with_the_request_context() {
    let view =
        View::page("Component").component(AsyncComponent::new(|ctx: ViewContext| async move {
            Ok::<_, ViewError>(html! {
                crate = rume_views;
                <p class="tenant" data-tenant=(ctx.tenant().unwrap_or("none"))>{ "ok" }</p>
            })
        }));

    let chunks: Vec<Html> = view
        .render_stream(&ViewContext::new().with_tenant("acme"))
        .collect()
        .await;
    let doc = document(&chunks);

    assert!(doc.contains("<p class=\"tenant\" data-tenant=\"acme\">ok</p>"));
}

#[tokio::test]
async fn streaming_view_responds_with_chunked_html() {
    let view = View::page("HTTP").body(Html::raw("<p>hello</p>"));
    let response = StreamingView::new(view, ViewContext::new()).into_response();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let body = String::from_utf8(body.to_vec()).expect("utf-8 body");
    assert!(body.starts_with("<!DOCTYPE html>"));
    assert!(body.contains("<p>hello</p>"));
    assert!(body.ends_with("</html>"));
}

#[tokio::test]
async fn view_into_response_matches_the_streaming_adapter() {
    let view = View::page("HTTP").suspense(Html::raw("<p>loading</p>"), async {
        Ok(Html::raw("<p>ready</p>"))
    });
    let response = view.into_response(&ViewContext::new());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let body = String::from_utf8(body.to_vec()).expect("utf-8 body");

    assert!(body.contains("<p>ready</p>"));
    assert!(!body.contains("loading"));
}
