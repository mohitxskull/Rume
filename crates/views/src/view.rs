//! Full-page composition: typed head metadata, layouts, [`View`], and
//! streaming.

use std::future::Future;
use std::time::Duration;

use crate::component::Component;
use crate::context::ViewContext;
use crate::fragment::Fragment;
use crate::html::{Html, escape_attribute, escape_text, is_safe_href};
use crate::stream::ViewStream;

/// Typed document metadata rendered into `<head>`.
///
/// Every value is escaped for its output context; nothing is interpolated as
/// raw markup.
///
/// ```
/// use rume_views::Head;
///
/// let head = Head::new()
///     .title("Posts · Rume")
///     .description("Latest posts")
///     .og("Posts");
/// assert!(head.render().as_str().contains("Posts · Rume"));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    title: Option<String>,
    description: Option<String>,
    canonical: Option<String>,
    og_title: Option<String>,
    og_description: Option<String>,
    og_image: Option<String>,
    og_url: Option<String>,
    og_type: Option<String>,
}

impl Head {
    /// Creates empty head metadata.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the document `<title>`.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Sets the `<meta name="description">` value.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the `<link rel="canonical">` URL.
    pub fn canonical(mut self, canonical: impl Into<String>) -> Self {
        self.canonical = Some(canonical.into());
        self
    }

    /// Sets `og:title` (convenience for the common case).
    pub fn og(mut self, title: impl Into<String>) -> Self {
        self.og_title = Some(title.into());
        self
    }

    /// Sets `og:title`.
    pub fn og_title(mut self, title: impl Into<String>) -> Self {
        self.og_title = Some(title.into());
        self
    }

    /// Sets `og:description`.
    pub fn og_description(mut self, description: impl Into<String>) -> Self {
        self.og_description = Some(description.into());
        self
    }

    /// Sets `og:image`.
    pub fn og_image(mut self, image: impl Into<String>) -> Self {
        self.og_image = Some(image.into());
        self
    }

    /// Sets `og:url`.
    pub fn og_url(mut self, url: impl Into<String>) -> Self {
        self.og_url = Some(url.into());
        self
    }

    /// Sets `og:type`.
    pub fn og_type(mut self, kind: impl Into<String>) -> Self {
        self.og_type = Some(kind.into());
        self
    }

    /// Renders the metadata tags.
    pub fn render(&self) -> Html {
        let mut tags: Vec<String> = Vec::new();

        if let Some(title) = &self.title {
            tags.push(format!("<title>{}</title>", escape_text(title)));
        }
        if let Some(description) = &self.description {
            tags.push(meta_tag("name", "description", description));
        }
        if let Some(canonical) = &self.canonical {
            let href = if is_safe_href(canonical) {
                canonical.as_str()
            } else {
                tracing::warn!("blocked an unsafe canonical URL scheme");
                "#"
            };
            tags.push(format!(
                "<link rel=\"canonical\" href=\"{}\">",
                escape_attribute(href)
            ));
        }
        for (property, value) in [
            ("og:title", self.og_title.as_ref()),
            ("og:description", self.og_description.as_ref()),
            ("og:image", self.og_image.as_ref()),
            ("og:url", self.og_url.as_ref()),
            ("og:type", self.og_type.as_ref()),
        ] {
            if let Some(value) = value {
                tags.push(meta_tag("property", property, value));
            }
        }

        Html::raw(tags.join("\n"))
    }
}

fn meta_tag(attribute: &str, name: &str, content: &str) -> String {
    format!(
        "<meta {attribute}=\"{}\" content=\"{}\">",
        escape_attribute(name),
        escape_attribute(content)
    )
}

/// The head and body handed to a layout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Page {
    /// Typed head metadata.
    pub head: Head,
    /// Rendered body markup.
    pub body: Html,
}

/// A layout renders a [`Page`] into a complete HTML document.
///
/// Layouts are synchronous in V2. When a view with a custom layout is
/// streamed, the document is rendered as a single chunk and deferred
/// fragments contribute their fallbacks; use the default layout (or
/// [`View::render_stream`] directly) for true streaming.
pub type Layout = fn(&ViewContext, Page) -> Html;

/// A complete HTML page.
///
/// # Examples
///
/// ```
/// use rume_views::{Head, Html, View, ViewContext};
///
/// let view = View::page("Home")
///     .head(Head::new().title("Home · Example").description("Welcome"))
///     .body(Html::raw("<h1>Hello</h1>"));
///
/// let html = view.render(&ViewContext::new());
/// assert!(html.as_str().starts_with("<!DOCTYPE html>"));
/// assert!(html.as_str().contains("<title>Home · Example</title>"));
/// assert!(html.as_str().contains("<h1>Hello</h1>"));
/// ```
#[derive(Debug, Default)]
pub struct View {
    head: Head,
    body: Vec<Fragment>,
    layout: Option<Layout>,
}

impl View {
    /// Creates a page with a title.
    ///
    /// ```
    /// use rume_views::{View, ViewContext};
    ///
    /// let page = View::page("Home").render(&ViewContext::new());
    /// assert!(page.as_str().contains("<title>Home</title>"));
    /// ```
    pub fn page(title: impl Into<String>) -> Self {
        Self {
            head: Head::new().title(title),
            body: Vec::new(),
            layout: None,
        }
    }

    /// Replaces the head metadata.
    pub fn head(mut self, head: Head) -> Self {
        self.head = head;
        self
    }

    /// Sets an explicit layout.
    pub fn layout(mut self, layout: Layout) -> Self {
        self.layout = Some(layout);
        self
    }

    /// Appends a body fragment.
    ///
    /// Unlike V1, repeated calls append instead of replacing: a streaming body
    /// is an ordered sequence of fragments.
    ///
    /// ```
    /// use rume_views::{View, ViewContext, html};
    ///
    /// let view = View::page("Home").body(html! { crate = rume_views; <h1>"Hello"</h1> });
    /// assert!(view.render(&ViewContext::new()).as_str().contains("<h1>Hello</h1>"));
    /// ```
    pub fn body(mut self, body: impl Into<Fragment>) -> Self {
        self.body.push(body.into());
        self
    }

    /// Appends an explicit fragment.
    pub fn fragment(mut self, fragment: Fragment) -> Self {
        self.body.push(fragment);
        self
    }

    /// Appends a component.
    pub fn component<C>(self, component: C) -> Self
    where
        C: Component + Send + 'static,
        C::Future: 'static,
    {
        self.fragment(Fragment::component(component))
    }

    /// Appends a deferred fragment from a future.
    pub fn deferred<F>(self, future: F) -> Self
    where
        F: Future<Output = Result<Html, crate::ViewError>> + Send + 'static,
    {
        self.fragment(Fragment::future(future))
    }

    /// Appends a suspense boundary.
    pub fn suspense<F>(self, fallback: impl Into<Html>, future: F) -> Self
    where
        F: Future<Output = Result<Html, crate::ViewError>> + Send + 'static,
    {
        self.fragment(Fragment::suspense_future(fallback, future))
    }

    /// Appends a suspense boundary with a per-boundary timeout.
    pub fn suspense_with_timeout<F>(
        self,
        fallback: impl Into<Html>,
        future: F,
        timeout: Duration,
    ) -> Self
    where
        F: Future<Output = Result<Html, crate::ViewError>> + Send + 'static,
    {
        self.fragment(Fragment::suspense_future(fallback, future).with_timeout(timeout))
    }

    /// Renders the page synchronously.
    ///
    /// Deferred fragments cannot be awaited here: each contributes its fallback
    /// (empty for plain deferred fragments). Use [`View::render_stream`] to run
    /// them.
    pub fn render(&self, ctx: &ViewContext) -> Html {
        let mut body = Html::empty();
        for fragment in &self.body {
            body.push(fragment.fallback());
        }
        let page = Page {
            head: self.head.clone(),
            body,
        };
        match self.layout {
            Some(layout) => layout(ctx, page),
            None => document_layout(ctx, page),
        }
    }

    /// Renders the page as an ordered stream of HTML chunks.
    ///
    /// The document shell (doctype, `<head>`, and the opening `<body>`) is the
    /// first chunk, before any body fragment is awaited. Body fragments are
    /// then emitted in declaration order even when later fragments resolve
    /// first, and the closing tags are the final chunk.
    ///
    /// Suspense boundaries record their errors on the returned
    /// [`ViewStream`] instead of failing the page. Timeouts need a Tokio
    /// runtime with time enabled.
    /// Renders the page as a stream.
    ///
    /// ```
    /// use rume_views::{View, ViewContext};
    ///
    /// let stream = View::page("Home").render_stream(&ViewContext::new());
    /// drop(stream);
    /// ```
    pub fn render_stream(self, ctx: &ViewContext) -> ViewStream {
        let View { head, body, layout } = self;
        if let Some(layout) = layout {
            let mut fallback_body = Html::empty();
            for fragment in &body {
                fallback_body.push(fragment.fallback());
            }
            let page = Page {
                head,
                body: fallback_body,
            };
            return ViewStream::single(layout(ctx, page));
        }

        let (prefix, suffix) = document_shell(&head);
        ViewStream::streaming(Html::raw(prefix), Html::raw(suffix), body, ctx)
    }
}

/// The default layout: a complete, standards-shaped HTML document.
fn document_layout(_ctx: &ViewContext, page: Page) -> Html {
    let (mut doc, suffix) = document_shell(&page.head);
    doc.push_str(page.body.as_str());
    doc.push_str(&suffix);
    Html::raw(doc)
}

/// The streaming document shell: everything through `<body>`, plus the closing
/// suffix.
fn document_shell(head: &Head) -> (String, String) {
    let mut prefix = String::from(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n",
    );

    let head = head.render();
    if !head.is_empty() {
        prefix.push_str(head.as_str());
        prefix.push('\n');
    }

    prefix.push_str("</head>\n<body>");
    (prefix, String::from("</body>\n</html>"))
}

#[cfg(test)]
mod tests {
    use super::{Head, Page, View};
    use crate::context::ViewContext;
    use crate::html::Html;

    #[test]
    fn head_renders_typed_metadata() {
        let head = Head::new()
            .title("Posts · Rume")
            .description("All posts")
            .canonical("https://example.com/posts")
            .og("Posts")
            .og_type("website");

        assert_eq!(
            head.render().as_str(),
            "<title>Posts · Rume</title>\n\
             <meta name=\"description\" content=\"All posts\">\n\
             <link rel=\"canonical\" href=\"https://example.com/posts\">\n\
             <meta property=\"og:title\" content=\"Posts\">\n\
             <meta property=\"og:type\" content=\"website\">"
        );
    }

    #[test]
    fn head_canonical_blocks_unsafe_schemes() {
        for unsafe_url in [
            "javascript:alert(1)",
            "  JaVaScRiPt:1",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "//evil.com",
            "/\\evil.com",
        ] {
            let head = Head::new().canonical(unsafe_url);
            assert!(
                head.render().as_str().contains("href=\"#\""),
                "{unsafe_url:?} must fall back to #"
            );
        }
    }

    #[test]
    fn head_escapes_every_context() {
        let head = Head::new()
            .title("A & <B>")
            .description(r#""quoted" & <tagged>"#)
            .canonical("/search?q=a&b=c");

        assert_eq!(
            head.render().as_str(),
            "<title>A &amp; &lt;B&gt;</title>\n\
             <meta name=\"description\" content=\"&quot;quoted&quot; &amp; &lt;tagged&gt;\">\n\
             <link rel=\"canonical\" href=\"/search?q=a&amp;b=c\">"
        );
    }

    #[test]
    fn empty_head_renders_nothing() {
        assert!(Head::new().render().is_empty());
    }

    #[test]
    fn view_renders_a_full_document() {
        let view = View::page("Home")
            .head(Head::new().title("Home").description("Welcome"))
            .body(Html::raw("<main>Hello</main>"));

        let rendered = view.render(&ViewContext::new());

        assert!(rendered.as_str().starts_with("<!DOCTYPE html>"));
        assert!(rendered.as_str().contains("<html lang=\"en\">"));
        assert!(rendered.as_str().contains("<title>Home</title>"));
        assert!(
            rendered
                .as_str()
                .contains("<meta name=\"description\" content=\"Welcome\">")
        );
        assert!(
            rendered
                .as_str()
                .contains("<body><main>Hello</main></body>")
        );
        assert!(rendered.as_str().ends_with("</html>"));
    }

    #[test]
    fn explicit_layout_receives_head_body_and_context() {
        fn shell(ctx: &ViewContext, page: Page) -> Html {
            Html::raw(format!(
                "<!DOCTYPE html><html><head>{}</head><body data-tenant=\"{}\">{}</body></html>",
                page.head.render(),
                crate::html::escape_attribute(ctx.tenant().unwrap_or("none")),
                page.body
            ))
        }

        let view = View::page("Dashboard")
            .layout(shell)
            .body(Html::raw("<h1>Dashboard</h1>"));
        let ctx = ViewContext::new().with_tenant("acme");

        assert_eq!(
            view.render(&ctx).as_str(),
            "<!DOCTYPE html><html><head><title>Dashboard</title></head>\
             <body data-tenant=\"acme\"><h1>Dashboard</h1></body></html>"
        );
    }

    #[test]
    fn synchronous_render_uses_deferred_fallbacks() {
        let view = View::page("Slow").suspense(
            Html::raw("<p>loading</p>"),
            std::future::pending::<Result<Html, crate::ViewError>>(),
        );

        let rendered = view.render(&ViewContext::new());
        assert!(rendered.as_str().contains("<p>loading</p>"));
    }
}
