//! Accessible, unstyled UI primitives for Rume views.
//!
//! `rume-ui` builds on [`rume_views`] and ships semantic HTML with the ARIA
//! wiring assistive technology needs, and no visual design. Every component is
//! a plain Rust value or function; there is no runtime registry, no JavaScript,
//! and no hidden state. Add your own CSS through the `class` hooks.
//!
//! ```
//! use rume_ui::{Button, ButtonKind, Field, Input, InputKind};
//!
//! let save = Button::new("Save").kind(ButtonKind::Submit).render();
//! assert_eq!(save.as_str(), "<button type=\"submit\">Save</button>");
//!
//! let email = Field::new("email", "Email")
//!     .input(|input| input.kind(InputKind::Email).required(true))
//!     .hint("We never share it.")
//!     .render();
//! assert!(email.as_str().contains("aria-describedby=\"email-hint\""));
//! ```
//!
//! Content parameters accept [`Html`] as trusted markup and `&str`/`String` as
//! text that is escaped through [`IntoContent`].

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod attrs;
mod dialog;
mod feedback;
mod form;
mod layout;
mod navigation;
mod table;

use std::borrow::Cow;

use rume_views::{Html, escape_text};

pub use dialog::Dialog;
pub use feedback::{Alert, Badge, Spinner, Tone, VisuallyHidden};
pub use form::{Button, ButtonKind, Field, Input, InputKind, Label};
pub use layout::Card;
pub use navigation::{Breadcrumb, Crumb, SkipLink};
pub use table::Table;

/// Content accepted by a component: trusted [`Html`] or text that is escaped.
///
/// ```
/// use rume_ui::IntoContent;
/// use rume_views::Html;
///
/// assert_eq!("<b>".into_content().as_str(), "&lt;b&gt;");
/// assert_eq!(Html::raw("<b>").into_content().as_str(), "<b>");
/// ```
pub trait IntoContent {
    /// Converts this value into trusted view content.
    fn into_content(self) -> Html;
}

impl IntoContent for Html {
    fn into_content(self) -> Html {
        self
    }
}

impl IntoContent for &Html {
    fn into_content(self) -> Html {
        self.clone()
    }
}

impl IntoContent for &str {
    fn into_content(self) -> Html {
        Html::raw(escape_text(self).into_owned())
    }
}

impl IntoContent for String {
    fn into_content(self) -> Html {
        Html::raw(escape_text(&self).into_owned())
    }
}

impl IntoContent for &String {
    fn into_content(self) -> Html {
        Html::raw(escape_text(self).into_owned())
    }
}

impl IntoContent for Cow<'_, str> {
    fn into_content(self) -> Html {
        Html::raw(escape_text(&self).into_owned())
    }
}
