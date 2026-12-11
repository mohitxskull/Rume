//! Trusted HTML markup, context-aware escaping, and the runtime support used by
//! the [`html!`](crate::html!) macro.

use std::borrow::Cow;
use std::fmt;

use rume_foundation::util::html::escape_html;
pub use rume_foundation::util::html::{HrefClass, classify_href, is_safe_href};

/// A fragment of trusted, already-valid HTML markup.
///
/// `Html` is the only type that renders without escaping. Construct it with
/// [`Html::raw`] (explicitly trusted) or through the [`html!`](crate::html!)
/// macro. Untrusted values interpolated into [`html!`](crate::html!) are escaped
/// unless they are already `Html`.
///
/// # Examples
///
/// ```
/// use rume_views::Html;
///
/// let trusted = Html::raw("<strong>Hello</strong>");
/// assert_eq!(trusted.to_string(), "<strong>Hello</strong>");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Html(String);

impl Html {
    /// Creates an empty fragment.
    pub fn empty() -> Self {
        Self(String::new())
    }

    /// Marks `markup` as trusted HTML.
    ///
    /// This constructor performs no validation or escaping: only pass markup
    /// that is already safe. Prefer the [`html!`](crate::html!) macro for
    /// ordinary rendering.
    pub fn raw(markup: impl Into<String>) -> Self {
        Self(markup.into())
    }

    /// Returns the rendered markup.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes the fragment and returns the rendered markup.
    pub fn into_string(self) -> String {
        self.0
    }

    /// Returns `true` when the fragment contains no markup.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Appends another trusted fragment.
    pub fn push(&mut self, other: Html) {
        self.0.push_str(&other.0);
    }
}

impl fmt::Display for Html {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for Html {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<Html> for String {
    fn from(html: Html) -> Self {
        html.0
    }
}

/// Escapes a value for an HTML text node.
///
/// Quotes are escaped as well; that is stricter than text nodes require and
/// keeps every view path on the same audited escaper.
pub fn escape_text(input: &str) -> Cow<'_, str> {
    escape_html(input)
}

/// Escapes a value for a double-quoted HTML attribute value.
pub fn escape_attribute(input: &str) -> Cow<'_, str> {
    escape_html(input)
}

/// Runtime support for [`html!`](crate::html!) expansions.
///
/// This module is an implementation detail: its API is not stable and must not
/// be called directly by applications.
#[doc(hidden)]
pub mod __private {
    use std::fmt;

    use super::{Html, escape_attribute, escape_text, is_safe_href};

    /// Wrapper used by the auto-ref specialization that decides whether an
    /// interpolated value is already trusted [`Html`] or needs escaping.
    pub struct Content<T>(pub T);

    /// Selects trusted passthrough for [`Html`] and escaped rendering for every
    /// other [`fmt::Display`] value.
    ///
    /// The `&Content<T>` fallback is selected by autoref only when no by-value
    /// `Content<Html>`-style impl applies; see the `html!` expansion.
    pub trait RenderContent {
        /// Renders the wrapped value.
        fn render_content(self) -> Html;
    }

    impl RenderContent for Content<Html> {
        fn render_content(self) -> Html {
            self.0
        }
    }

    /// Recursively unwraps arbitrarily borrowed [`Html`] so a `&&Html` never
    /// falls through to the `Display` fallback and gets escaped twice.
    pub trait AsHtml {
        /// Returns the trusted markup.
        fn as_html(&self) -> Html;
    }

    impl AsHtml for Html {
        fn as_html(&self) -> Html {
            self.clone()
        }
    }

    impl<T: AsHtml + ?Sized> AsHtml for &T {
        fn as_html(&self) -> Html {
            (*self).as_html()
        }
    }

    impl<T: AsHtml> RenderContent for Content<&T> {
        fn render_content(self) -> Html {
            self.0.as_html()
        }
    }

    impl<T: fmt::Display> RenderContent for &Content<T> {
        fn render_content(self) -> Html {
            Html(escape_text(&self.0.to_string()).into_owned())
        }
    }

    /// Accumulates markup emitted by an [`html!`](crate::html!) expansion.
    pub struct HtmlBuilder {
        out: String,
    }

    impl Default for HtmlBuilder {
        fn default() -> Self {
            Self::new()
        }
    }

    impl HtmlBuilder {
        /// Creates an empty builder.
        pub fn new() -> Self {
            Self { out: String::new() }
        }

        /// Appends markup that the macro generated from validated tag and
        /// attribute names.
        pub fn raw(&mut self, markup: &str) {
            self.out.push_str(markup);
        }

        /// Appends escaped text content.
        pub fn text(&mut self, text: &str) {
            self.out.push_str(&escape_text(text));
        }

        /// Appends an escaped double-quoted attribute value.
        pub fn attr<T: fmt::Display>(&mut self, value: T) {
            self.out.push_str(&escape_attribute(&value.to_string()));
        }

        /// Appends a URL-valued attribute after scheme validation.
        ///
        /// Unsafe schemes never reach the output: `href`/`action`/`formaction`
        /// fall back to `#` and `src` to the empty string, with a warning.
        pub fn url_attr(&mut self, name: &str, value: impl fmt::Display) {
            let value = value.to_string();
            let safe = if is_safe_href(&value) {
                value.as_str()
            } else {
                tracing::warn!(
                    attribute = name,
                    "blocked an unsafe URL scheme in an html! attribute"
                );
                if name.eq_ignore_ascii_case("src") {
                    ""
                } else {
                    "#"
                }
            };
            self.out.push(' ');
            self.out.push_str(name);
            self.out.push_str("=\"");
            self.attr(safe);
            self.out.push('"');
        }

        /// Appends an already-rendered fragment.
        pub fn html(&mut self, html: Html) {
            self.out.push_str(html.as_str());
        }

        /// Finishes the fragment.
        pub fn finish(self) -> Html {
            Html(self.out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::__private::{Content, RenderContent};
    use super::{Html, escape_attribute, escape_text};

    const PAYLOAD: &str = r#"<script>alert("xss") & 'more'</script>"#;

    #[test]
    fn double_borrowed_html_is_not_double_escaped() {
        let leaf = Html::raw("<b>x</b>");
        let refs = [&leaf];
        let rendered = refs
            .iter()
            .map(|h: &&Html| crate::html! { crate = crate; { h } })
            .collect::<Vec<_>>();
        assert_eq!(rendered[0].as_str(), "<b>x</b>");
    }

    #[test]
    fn url_attr_blocks_unsafe_schemes() {
        for (name, value, expected) in [
            ("href", "javascript:alert(1)", "#"),
            ("action", "  JaVaScRiPt:1", "#"),
            ("formaction", "//evil.com", "#"),
            ("src", "data:text/html,x", ""),
            ("href", "https://example.com/x", "https://example.com/x"),
            ("src", "/img.png", "/img.png"),
        ] {
            let mut builder = super::__private::HtmlBuilder::new();
            builder.url_attr(name, value);
            assert_eq!(
                builder.finish().as_str(),
                format!(" {name}=\"{expected}\""),
                "{name}={value}"
            );
        }
    }

    #[test]
    fn text_escaping_neutralizes_markup_and_entities() {
        assert_eq!(
            escape_text(PAYLOAD),
            "&lt;script&gt;alert(&quot;xss&quot;) &amp; &#x27;more&#x27;&lt;/script&gt;"
        );
        assert_eq!(escape_text("plain text"), "plain text");
        // Entities are escaped again: the input is raw text, not markup.
        assert_eq!(escape_text("&amp;"), "&amp;amp;");
    }

    #[test]
    fn attribute_escaping_neutralizes_quote_breakout() {
        assert_eq!(
            escape_attribute(r#"" onmouseover="alert(1)"#),
            "&quot; onmouseover=&quot;alert(1)"
        );
        assert_eq!(escape_attribute("safe-value_1"), "safe-value_1");
    }

    #[test]
    fn raw_html_renders_verbatim() {
        let html = Html::raw("<b>bold</b>");
        assert_eq!(html.as_str(), "<b>bold</b>");
        assert_eq!(html.to_string(), "<b>bold</b>");
        assert_eq!(String::from(html), "<b>bold</b>");
    }

    #[test]
    fn content_passes_html_through_without_escaping() {
        let html = Html::raw("<b>bold</b>");
        assert_eq!(Content(html.clone()).render_content(), html);
        assert_eq!(Content(&html).render_content(), html);
        assert_eq!(Content(&&html).render_content(), html);
    }

    #[test]
    fn content_escapes_display_values() {
        assert_eq!(
            Content(PAYLOAD).render_content().as_str(),
            "&lt;script&gt;alert(&quot;xss&quot;) &amp; &#x27;more&#x27;&lt;/script&gt;"
        );
        assert_eq!(Content(42_u32).render_content().as_str(), "42");
        assert_eq!(
            Content(String::from("<i>")).render_content().as_str(),
            "&lt;i&gt;"
        );
    }
}
