//! Full-page composition: typed head metadata, layouts, and [`View`].

use crate::context::ViewContext;
use crate::html::{Html, escape_attribute, escape_text};

/// Typed document metadata rendered into `<head>`.
///
/// Every value is escaped for its output context; nothing is interpolated as
/// raw markup.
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
            tags.push(format!(
                "<link rel=\"canonical\" href=\"{}\">",
                escape_attribute(canonical)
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
#[derive(Clone, Debug, Default)]
pub struct View {
    head: Head,
    body: Html,
    layout: Option<Layout>,
}

impl View {
    /// Creates a page with a title.
    pub fn page(title: impl Into<String>) -> Self {
        Self {
            head: Head::new().title(title),
            body: Html::empty(),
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

    /// Sets the rendered body.
    pub fn body(mut self, body: Html) -> Self {
        self.body = body;
        self
    }

    /// Renders the page with `ctx`, using the configured layout or the default
    /// document layout.
    pub fn render(&self, ctx: &ViewContext) -> Html {
        let page = Page {
            head: self.head.clone(),
            body: self.body.clone(),
        };
        match self.layout {
            Some(layout) => layout(ctx, page),
            None => document_layout(ctx, page),
        }
    }
}

/// The default layout: a complete, standards-shaped HTML document.
fn document_layout(_ctx: &ViewContext, page: Page) -> Html {
    let mut doc = String::from(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n",
    );

    let head = page.head.render();
    if !head.is_empty() {
        doc.push_str(head.as_str());
        doc.push('\n');
    }

    doc.push_str("</head>\n<body>");
    doc.push_str(page.body.as_str());
    doc.push_str("</body>\n</html>");
    Html::raw(doc)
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
}
