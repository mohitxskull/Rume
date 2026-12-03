//! HTML-first views for Rume: trusted markup, escaped interpolation, typed head
//! metadata, layouts, and an inspectable `html!` macro.
//!
//! Every interpolated value is escaped unless it is already [`Html`]; raw
//! markup requires the explicit [`Html::raw`] constructor. Components are plain
//! functions over [`ViewContext`] — there is no runtime component registry.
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
//! When rendering through the `rume` facade (`rume::views`), the
//! `crate = rume_views;` prefix is unnecessary: the macro defaults to
//! `::rume::views`.

#![forbid(unsafe_code)]

pub mod context;
pub mod html;
pub mod view;

pub use context::{Component, ViewContext};
pub use html::{Html, escape_attribute, escape_text};
pub use rume_macros::html;
pub use view::{Head, Layout, Page, View};

#[doc(hidden)]
pub use html::__private;
