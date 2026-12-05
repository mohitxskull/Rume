//! Navigation primitives: breadcrumbs and skip links.

use rume_views::{Html, html};

use crate::IntoContent;

/// One breadcrumb entry: a link or the current page.
#[derive(Clone, Debug)]
pub struct Crumb {
    label: Html,
    href: Option<String>,
}

impl Crumb {
    /// A link to another page.
    pub fn link(label: impl IntoContent, href: impl Into<String>) -> Self {
        Self {
            label: label.into_content(),
            href: Some(href.into()),
        }
    }

    /// The current page (rendered with `aria-current="page"`).
    pub fn current(label: impl IntoContent) -> Self {
        Self {
            label: label.into_content(),
            href: None,
        }
    }
}

/// An accessible breadcrumb trail.
#[derive(Clone, Debug, Default)]
pub struct Breadcrumb {
    crumbs: Vec<Crumb>,
    label: Option<String>,
}

impl Breadcrumb {
    /// Creates a breadcrumb from ordered crumbs.
    pub fn new(crumbs: impl IntoIterator<Item = Crumb>) -> Self {
        Self {
            crumbs: crumbs.into_iter().collect(),
            label: None,
        }
    }

    /// Overrides the navigation label (`aria-label`, default `"Breadcrumb"`).
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Renders the breadcrumb.
    pub fn render(&self) -> Html {
        let mut items = Html::empty();
        for crumb in &self.crumbs {
            let item = match &crumb.href {
                Some(href) if is_safe_href(href) => {
                    html! { crate = rume_views; <li><a href=(href.as_str())>{ &crumb.label }</a></li> }
                }
                // Why: an unsafe scheme (`javascript:`, `data:`, ...) or an
                // open-redirect shape is rendered as plain text instead of an
                // executable link; escaping alone does not stop scheme-based
                // XSS. It is not the current page, so no `aria-current`.
                Some(_) => {
                    html! { crate = rume_views; <li><span>{ &crumb.label }</span></li> }
                }
                None => {
                    html! { crate = rume_views; <li><span aria-current="page">{ &crumb.label }</span></li> }
                }
            };
            items.push(item);
        }
        let label = self.label.as_deref().unwrap_or("Breadcrumb");
        html! {
            crate = rume_views;
            <nav aria-label=(label)>
                <ol class="breadcrumb">{ items }</ol>
            </nav>
        }
    }
}

/// Whether `href` is a relative path/anchor or an allowlisted absolute scheme.
///
/// Control characters and whitespace are ignored when deciding, matching how
/// browsers normalize URLs before executing them.
fn is_safe_href(href: &str) -> bool {
    let normalized: String = href
        .chars()
        .filter(|ch| !ch.is_ascii_control() && !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if normalized.is_empty() {
        return false;
    }
    if normalized.starts_with("http://")
        || normalized.starts_with("https://")
        || normalized.starts_with("mailto:")
    {
        return true;
    }
    // Relative URLs and fragments; `//host` is protocol-relative (not relative).
    // Browsers treat `\` like `/` in http(s) URLs, so `/\host` and `\\host` are
    // protocol-relative open redirects too.
    if normalized.starts_with("//") || normalized.starts_with("/\\") || normalized.starts_with('\\')
    {
        return false;
    }
    normalized.starts_with('/')
        || normalized.starts_with("./")
        || normalized.starts_with("../")
        || normalized.starts_with('#')
        || normalized.starts_with('?')
        || !normalized.contains(':')
}

/// A skip link that jumps keyboard users to the main content.
#[derive(Clone, Debug)]
pub struct SkipLink {
    target: String,
    label: Html,
}

impl SkipLink {
    /// Creates a skip link to `#target`.
    pub fn new(target: impl Into<String>, label: impl IntoContent) -> Self {
        Self {
            target: target.into(),
            label: label.into_content(),
        }
    }

    /// Renders the skip link.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <a href=(format!("#{}", self.target)) class="skip-link">{ &self.label }</a>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Breadcrumb, Crumb, SkipLink};

    #[test]
    fn breadcrumb_marks_the_current_page() {
        let breadcrumb = Breadcrumb::new([
            Crumb::link("Home", "/"),
            Crumb::link("Posts", "/posts"),
            Crumb::current("Hello"),
        ])
        .render();
        assert_eq!(
            breadcrumb.as_str(),
            "<nav aria-label=\"Breadcrumb\"><ol class=\"breadcrumb\"><li><a href=\"/\">Home</a></li><li><a href=\"/posts\">Posts</a></li><li><span aria-current=\"page\">Hello</span></li></ol></nav>"
        );
    }

    #[test]
    fn breadcrumb_escapes_labels_and_hrefs() {
        let breadcrumb = Breadcrumb::new([Crumb::link("\"><script>", "/\"><script>")]).render();
        assert!(breadcrumb.as_str().contains("&quot;&gt;&lt;script&gt;"));
        assert!(!breadcrumb.as_str().contains("<script>"));
    }

    #[test]
    fn breadcrumb_never_renders_unsafe_href_schemes() {
        for href in [
            "javascript:alert(1)",
            "  JaVaScRiPt:alert(1)",
            "java\tscript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "//evil.example/x",
            "/\\evil.example/x",
            "\\\\evil.example/x",
            "   ",
        ] {
            let rendered = Breadcrumb::new([Crumb::link("x", href)]).render();
            assert!(
                !rendered.as_str().contains("<a href"),
                "unsafe href {href:?} must not render a link: {rendered}"
            );
            assert!(
                !rendered.as_str().contains("aria-current"),
                "a rejected link is not the current page: {rendered}"
            );
        }

        for href in [
            "/",
            "/posts",
            "./a",
            "../a",
            "#top",
            "?q=1",
            "https://example.com",
            "mailto:a@b.c",
        ] {
            let rendered = Breadcrumb::new([Crumb::link("x", href)]).render();
            assert!(
                rendered.as_str().contains("<a href"),
                "safe href {href:?} must render a link: {rendered}"
            );
        }
    }

    #[test]
    fn skip_link_points_at_the_target() {
        assert_eq!(
            SkipLink::new("main", "Skip to content").render().as_str(),
            "<a href=\"#main\" class=\"skip-link\">Skip to content</a>"
        );
    }
}
