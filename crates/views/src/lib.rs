//! HTML-first views for Rume: trusted markup, escaped interpolation, typed head
//! metadata, layouts, async components, and streaming suspense boundaries.
//!
//! Every interpolated value is escaped unless it is already [`Html`]; raw
//! markup requires the explicit [`Html::raw`] constructor. Components are plain
//! functions or values over [`ViewContext`] — there is no runtime component
//! registry.
//!
//! # Example
//!
//! ```
//! use rume_views::{Head, View, ViewContext, html};
//!
//! let ctx = ViewContext::new().with_tenant("acme");
//! let body = html! {
//!     crate = rume_views;
//!     <article class="card" data-tenant=(ctx.tenant().unwrap_or("none"))>
//!         <h1>{ "Hello & welcome" }</h1>
//!     </article>
//! };
//!
//! let page = View::page("Home")
//!     .head(Head::new().title("Home").description("Welcome"))
//!     .body(body)
//!     .render(&ctx);
//!
//! assert!(page.as_str().contains("Hello &amp; welcome"));
//! assert!(page.as_str().contains("data-tenant=\"acme\""));
//! ```
//!
//! # Streaming and suspense
//!
//! [`View::render_stream`] flushes the document shell first and then emits body
//! fragments in declaration order, even when a later fragment resolves first.
//! A suspense boundary is a fragment with a fallback and an optional timeout:
//!
//! ```
//! use std::time::Duration;
//!
//! use rume_views::{Html, View, ViewContext, ViewError};
//!
//! let view = View::page("Dashboard").suspense_with_timeout(
//!     Html::raw("<p>loading…</p>"),
//!     async { Ok::<_, ViewError>(Html::raw("<p>metrics</p>")) },
//!     Duration::from_secs(5),
//! );
//!
//! let _stream = view.render_stream(&ViewContext::new());
//! ```
//!
//! V2 ships the builder API ([`View::suspense`], [`View::suspense_with_timeout`],
//! [`Fragment::suspense`]). The `@suspense` form inside [`html!`] is not part of
//! V2: `html!` stays a synchronous markup builder.
//!
//! When rendering through the `rume` facade (`rume::views`), the
//! `crate = rume_views;` prefix is unnecessary: the macro defaults to
//! `::rume::views`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod component;
pub mod context;
pub mod fragment;
pub mod html;
pub mod island;
pub mod live;
pub mod stream;
pub mod view;

pub use component::{AsyncComponent, Component, ComponentFuture, ViewError};
pub use context::ViewContext;
pub use fragment::Fragment;
pub use html::{Html, escape_attribute, escape_text};
pub use island::{Island, IslandAssets, IslandError, MAX_ISLAND_NAME_LEN, render_island};
#[cfg(feature = "live")]
pub use live::RealtimeLiveSource;
pub use live::{
    LIVE_CLIENT_JS, LiveError, LiveEvent, LiveFragment, LiveFuture, LiveRecvFuture, LiveRegistry,
    LiveSource, MemoryLiveSender, MemoryLiveSource, PATCH_EVENT, Patch, PatchMode, live_sse,
};
pub use rume_macros::{html, live};
pub use stream::{StreamingView, ViewStream};
pub use view::{Head, Layout, Page, View};

#[doc(hidden)]
pub use html::__private;
