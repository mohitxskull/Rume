---
title: Views
description: Escaped HTML, the html! macro, head metadata, streaming, suspense, and live fragments.
tags: [views, html, templating, streaming, suspense, live]
crate: rume-views
capability: views
version: 0.1
summary: rume-views renders HTML-first pages with a trusted Html type, an html! markup macro that escapes every interpolation, typed head metadata, layouts, and an axum streaming adapter. Deferred fragments form suspense boundaries with fallbacks and timeouts, and live fragments re-render on events and stream morph patches over SSE.
---

# Views

Enable the `views` feature; `rume::views` re-exports `rume-views`. Every
interpolated value is escaped unless it is already `Html`, and raw markup
requires the explicit `Html::raw` constructor.

## Html and escaping

```rust
use rume::views::Html;

let trusted = Html::raw("<strong>Hello</strong>");
assert_eq!(trusted.as_str(), "<strong>Hello</strong>");
```

`Html` is the only type that renders without escaping. `Html::empty` creates an
empty fragment, `push` appends another trusted fragment, and
`escape_text`/`escape_attribute` expose the shared escaper.

## The html! macro

```rust
use rume::views::{html, Html, ViewContext};

let ctx = ViewContext::new().with_tenant("acme");
let body = html! {
    <article class="card" data-tenant=(ctx.tenant().unwrap_or("none"))>
        <h1>{ "Hello & welcome" }</h1>
    </article>
};
```

Outside the facade, start the macro body with `crate = rume_views;` to select the
runtime path. Attribute values may be written as `(expr)` or `{ expr }`; literal
strings and interpolated `Display` values are escaped, while interpolated `Html`
passes through without double escaping. `html!` is a synchronous markup builder:
the `@suspense` form is not part of V2.

## Head, View, and layouts

```rust
use rume::views::{Head, Html, View, ViewContext};

let page = View::page("Home")
    .head(Head::new().title("Home").description("Welcome"))
    .body(Html::raw("<h1>Hello</h1>"))
    .render(&ViewContext::new());
```

`Head` carries typed metadata (`title`, `description`, `canonical`, `og`,
`og_title`, `og_description`, `og_image`, `og_url`, `og_type`), escaped per
output context. `View` composes `body`, `fragment`, `component`, `deferred`,
`suspense`, and `suspense_with_timeout`; repeated `body` calls append. `render`
uses the default layout or a custom `Layout` set with `View::layout`
(`fn(&ViewContext, Page) -> Html`); `Page` pairs `head` with rendered `body`.

## ViewContext

`ViewContext` is an `Arc`-backed request context carrying an optional
`request_id`, resolved `tenant`, and authenticated `subject`; cloning it into
async components is cheap.

## Components

`Component` is implemented for `Html`, `Result<Html, ViewError>`,
`ComponentFuture`, and `AsyncComponent::new(|ctx: ViewContext| async move { ... })`.
Components are ordinary values or functions; there is no runtime component
registry. `ViewError` is `Timeout { timeout }` or `Failed`, and its messages are
fixed: internal details stay in server logs, never in rendered HTML.

## Streaming

`View::render_stream(&ctx)` returns a `ViewStream`. The document shell (doctype,
head, opening body) is the first chunk, body fragments follow in declaration
order even when a later fragment resolves first, and closing tags are last.

A custom `Layout` is synchronous (`fn(&ViewContext, Page) -> Html`), so it
cannot split the document around the streamed body: a view with a custom layout
streams as a single chunk with deferred fragments rendered as their fallbacks.
Use the default layout (or `View::render_stream` directly) when true streaming
matters.
Suspense errors are recorded on the stream (`errors`, `into_errors`) and the
boundary's fallback is emitted instead. `StreamingView::new(view, ctx)` implements
`IntoResponse` as chunked `text/html; charset=utf-8`; `View::into_response(&ctx)`
is the shorthand.

## Suspense

`View::suspense(fallback, future)` and
`View::suspense_with_timeout(fallback, future, Duration)` append a boundary that
emits its fallback when the future fails or exceeds its per-boundary timeout.
Timeouts need a Tokio runtime with time enabled. Synchronous `render` cannot
await deferred fragments, so each contributes its fallback.

## Live fragments

A `LiveFragment` owns a stable DOM target id, a room/topic, and an async render
function. `LiveRegistry` is an explicit value (never a global) with
`try_register`, `with`, `get`, `remove`, `rooms`, and `patch_for`. Target ids must
be non-empty and contain only `[A-Za-z0-9_-]`; duplicate targets and empty rooms
are rejected. `View::live(&mut registry, fragment).await` embeds the current HTML
and registers it.

`live_sse(registry, source)` streams `rume:patch` SSE events. A `Patch` carries
`target`, `html`, and `mode` (`morph`) as JSON; the patch HTML is always the
fragment's rendered output, and event data is only used to look up a registered
target. `MemoryLiveSource::channel` is the in-memory event source, and
`RealtimeLiveSource::for_registry(&hub, tenant, &registry)` bridges
`RealtimeHub` rooms (feature `live`, enabled by default). `LIVE_CLIENT_JS` is a
dependency-free client that subscribes to the endpoint in
`data-rume-live` and applies id-preserving morph patches.

## UI primitives

`rume-ui` (facade feature `ui`, `rume::ui`) is an optional set of accessible,
unstyled components built on `rume-views`: buttons, inputs, labels, fields,
alerts, badges, spinners, visually hidden text, cards, breadcrumbs, skip links,
tables, and dialogs. They render semantic HTML with the ARIA wiring assistive
technology needs and no visual design; style them through the `class` hooks.

```rust
use rume::ui::{Button, ButtonKind, Field, InputKind, Tone, Alert};

let save = Button::new("Save").kind(ButtonKind::Submit).render();
let email = Field::new("email", "Email")
    .input(|input| input.kind(InputKind::Email).required(true))
    .hint("We never share it.")
    .render();
let alert = Alert::new("Saved.").tone(Tone::Success).render();
```

Content parameters accept `Html` as trusted markup and `&str`/`String` as text
that is escaped through `IntoContent`. Components are plain values with
`render() -> Html`; there is no component registry and no JavaScript.

## Frontend strategy

API-first, HTML-first, and SPA-first coexist in one application:

- **API-first:** `RouteSpec`, OpenAPI, and `rume openapi ts` for mobile, agents,
  and multiple clients.
- **HTML-first:** `rume-views` and `rume-ui` for docs, admin, dashboards, and
  content.
- **SPA-first:** bring your own frontend. Inertia is intentionally *not* part of
  core; it is a supported package-level pattern you can implement with the typed
  TS client and the broadcast bridge. A future `rume-inertia` package must stay
  opt-in, ship typed props, handle the `X-Inertia` protocol (409 reloads, 303
  after mutations), and never add a default JS stack.

## Related

- [Broadcasting](broadcasting.md)
- [Routing](routing.md)
