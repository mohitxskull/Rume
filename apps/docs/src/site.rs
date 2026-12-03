//! Docs site state, route handlers, and accessible HTML layout.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Path as AxumPath, Query};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use rume::RumeBuilder;
use rume_docs_mcp::{DocPage, DocsError, DocsIndex, doc_slug};
use rume_foundation::util::html::escape_html;
use serde::Deserialize;

use crate::markdown::render_markdown;

/// Shared docs site state built from the repository's Markdown tree.
#[derive(Clone)]
pub struct DocsSite {
    index: Arc<DocsIndex>,
}

impl DocsSite {
    /// Builds a documentation-only index from `root`.
    pub fn load(
        root: impl AsRef<Path>,
        version: impl Into<String>,
        sha: impl Into<String>,
    ) -> Result<Self, DocsError> {
        Ok(Self {
            index: Arc::new(DocsIndex::build_docs_only(root, version, sha)?),
        })
    }

    /// Wraps an already-built index.
    pub fn from_index(index: DocsIndex) -> Self {
        Self {
            index: Arc::new(index),
        }
    }

    /// The shared index backing pages and search.
    pub fn index(&self) -> &DocsIndex {
        &self.index
    }

    fn page(&self, slug: &str) -> Option<&DocPage> {
        self.index.docs.iter().find(|page| page.slug == slug)
    }
}

/// Mounts the docs site routes on a Rume application builder.
pub fn mount<E, C, S>(builder: RumeBuilder<E, C, S>, site: DocsSite) -> RumeBuilder<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    builder
        .get("/", landing)
        .get("/docs", docs_index_page)
        .get("/docs/{*path}", doc_page)
        .get("/search", search)
        .layer(Extension(site))
}

/// A plain Axum router for the docs site, used by tests and embedders.
pub fn router(site: DocsSite) -> Router {
    Router::new()
        .route("/", get(landing))
        .route("/docs", get(docs_index_page))
        .route("/docs/{*path}", get(doc_page))
        .route("/search", get(search))
        .layer(Extension(site))
}

async fn landing(Extension(site): Extension<DocsSite>) -> Html<String> {
    let body = format!(
        "<section class=\"hero\"><h1>Rume documentation</h1>\
         <p class=\"lede\">Guides, concepts, and reference for the Rume Rust web framework.</p>\
         {}</section>{}",
        search_form(None),
        render_groups(&site, true),
    );
    Html(layout(
        "Rume documentation",
        Some("Guides, concepts, and reference for the Rume Rust web framework."),
        &body,
    ))
}

async fn docs_index_page(Extension(site): Extension<DocsSite>) -> Html<String> {
    let body = format!(
        "<h1>Documentation</h1><p class=\"lede\">{} indexed pages, grouped by topic.</p>{}",
        site.index.docs.len(),
        render_groups(&site, true),
    );
    Html(layout(
        "Documentation",
        Some("Every Rume documentation page, grouped by topic."),
        &body,
    ))
}

async fn doc_page(
    Extension(site): Extension<DocsSite>,
    AxumPath(path): AxumPath<String>,
) -> Response {
    let slug = match normalize_doc_path(&path) {
        Ok(slug) => slug,
        Err(()) => {
            return not_found(
                StatusCode::BAD_REQUEST,
                "Invalid documentation path",
                "Paths must be relative and must not contain '..', hidden segments, or backslashes.",
            );
        }
    };

    if slug.is_empty() {
        return docs_index_page(Extension(site)).await.into_response();
    }

    let Some(page) = site.page(&slug) else {
        return not_found(
            StatusCode::NOT_FOUND,
            "Page not found",
            "This page does not exist. Browse the documentation index instead.",
        );
    };

    let markdown = page.lines[page.body_start.min(page.lines.len())..].join("\n");
    let title = page.frontmatter.title.as_deref().unwrap_or(&page.title);
    let description = page.frontmatter.description.as_deref();

    let mut body = String::from("<article class=\"doc\">");
    let toc = render_toc(page);
    if !toc.is_empty() {
        body.push_str("<nav class=\"toc\" aria-label=\"On this page\">");
        body.push_str(&toc);
        body.push_str("</nav>");
    }
    body.push_str("<div class=\"doc-body\">");
    body.push_str(&render_markdown(&markdown));
    body.push_str("</div></article>");

    Html(layout(title, description, &body)).into_response()
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
}

async fn search(
    Extension(site): Extension<DocsSite>,
    Query(params): Query<SearchParams>,
) -> Html<String> {
    let query = params.q.unwrap_or_default();
    let query = query.trim();

    let mut body = String::from("<h1>Search</h1>");
    body.push_str(&search_form((!query.is_empty()).then_some(query)));

    if query.is_empty() {
        body.push_str(
            "<p class=\"lede\">Enter a term to search titles, headings, and page text.</p>",
        );
    } else {
        let hits = site.index.search_docs(query, 20);
        body.push_str(&format!(
            "<p class=\"lede\">{} result{} for \u{201c}{}\u{201d}</p>",
            hits.len(),
            if hits.len() == 1 { "" } else { "s" },
            escape_html(query),
        ));

        if hits.is_empty() {
            body.push_str(
                "<p>No pages matched. Try a shorter or different term, or browse the \
                 <a href=\"/docs\">documentation index</a>.</p>",
            );
        } else {
            body.push_str("<ol class=\"results\">");
            for hit in &hits {
                let path = hit["path"].as_str().unwrap_or_default();
                let slug = doc_slug(path);
                let anchor = hit["anchor"].as_str().unwrap_or_default();
                let title = hit["title"].as_str().unwrap_or_default();
                let heading = hit["heading"].as_str().unwrap_or_default();
                let snippet = hit["snippet"].as_str().unwrap_or_default();

                body.push_str("<li><a href=\"/docs/");
                body.push_str(&escape_html(&slug));
                if !anchor.is_empty() {
                    body.push('#');
                    body.push_str(&escape_html(anchor));
                }
                body.push_str("\"><strong>");
                body.push_str(&escape_html(title));
                body.push_str("</strong>");
                if !heading.is_empty() && heading != title {
                    body.push_str(" <span class=\"heading\">");
                    body.push_str(&escape_html(heading));
                    body.push_str("</span>");
                }
                body.push_str("</a>");
                if !snippet.is_empty() {
                    body.push_str("<p class=\"snippet\">");
                    body.push_str(&escape_html(snippet));
                    body.push_str("</p>");
                }
                body.push_str("</li>");
            }
            body.push_str("</ol>");
        }
    }

    Html(layout(
        "Search",
        Some("Search the Rume documentation."),
        &body,
    ))
}

fn search_form(value: Option<&str>) -> String {
    let mut form = String::from(
        "<form class=\"search\" action=\"/search\" method=\"get\" role=\"search\">\
         <label for=\"q\">Search the docs</label>\
         <input id=\"q\" name=\"q\" type=\"search\" placeholder=\"routing, migrations, errors\u{2026}\" required",
    );
    if let Some(value) = value {
        form.push_str(" value=\"");
        form.push_str(&escape_html(value));
        form.push('"');
    }
    form.push_str("><button type=\"submit\">Search</button></form>");
    form
}

fn render_groups(site: &DocsSite, with_descriptions: bool) -> String {
    let mut groups: BTreeMap<&str, Vec<&DocPage>> = BTreeMap::new();
    for page in &site.index.docs {
        let group = page
            .slug
            .split_once('/')
            .map(|(group, _)| group)
            .unwrap_or("");
        groups.entry(group).or_default().push(page);
    }

    let mut out = String::new();
    for (group, pages) in groups {
        out.push_str("<section class=\"group\"><h2>");
        out.push_str(&escape_html(group_label(group)));
        out.push_str("</h2><ul class=\"pages\">");
        for page in pages {
            out.push_str("<li><a href=\"/docs/");
            out.push_str(&escape_html(&page.slug));
            out.push_str("\">");
            out.push_str(&escape_html(&page.title));
            out.push_str("</a>");
            if with_descriptions && let Some(description) = &page.frontmatter.description {
                out.push_str("<p>");
                out.push_str(&escape_html(description));
                out.push_str("</p>");
            }
            out.push_str("</li>");
        }
        out.push_str("</ul></section>");
    }
    out
}

fn group_label(group: &str) -> &str {
    match group {
        "" => "Overview",
        "getting-started" => "Getting started",
        "concepts" => "Concepts",
        "guides" => "Guides",
        "reference" => "Reference",
        other => other,
    }
}

fn render_toc(page: &DocPage) -> String {
    let sections: Vec<_> = page
        .sections
        .iter()
        .filter(|section| section.level >= 2)
        .collect();
    if sections.is_empty() {
        return String::new();
    }

    let mut out = String::from("<h2>On this page</h2><ul>");
    for section in sections {
        out.push_str("<li class=\"level-");
        out.push_str(&section.level.to_string());
        out.push_str("\"><a href=\"#");
        out.push_str(&escape_html(&section.anchor));
        out.push_str("\">");
        out.push_str(&escape_html(&section.heading));
        out.push_str("</a></li>");
    }
    out.push_str("</ul>");
    out
}

/// Normalizes a wildcard docs path to an index slug.
///
/// Rejects NUL bytes, backslashes, absolute paths, parent-directory segments,
/// and hidden segments. A trailing `.md` suffix is accepted and stripped.
fn normalize_doc_path(raw: &str) -> Result<String, ()> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return Err(());
    }

    let mut parts = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        let lower = part.to_ascii_lowercase();
        // Defense in depth: reject encoded traversal even if a caller hands us
        // a path that has not been percent-decoded yet.
        if part == ".."
            || part.starts_with('.')
            || lower.contains("%2e")
            || lower.contains("%2f")
            || lower.contains("%5c")
        {
            return Err(());
        }
        parts.push(part);
    }

    let mut slug = parts.join("/");
    if let Some(stripped) = slug.strip_suffix(".md") {
        slug = stripped.to_string();
    }
    Ok(slug)
}

fn not_found(status: StatusCode, heading: &str, message: &str) -> Response {
    let body = format!(
        "<h1>{}</h1><p class=\"lede\">{}</p><p><a href=\"/docs\">Browse the documentation</a></p>",
        escape_html(heading),
        escape_html(message),
    );
    (status, Html(layout(heading, None, &body))).into_response()
}

fn layout(title: &str, description: Option<&str>, body: &str) -> String {
    let title = if title == "Rume documentation" {
        title.to_string()
    } else {
        format!("{title} \u{b7} Rume")
    };
    let description = description.unwrap_or("Documentation for the Rume Rust web framework.");

    format!(
        "<!doctype html>\n\
         <html lang=\"en\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title>\n\
         <meta name=\"description\" content=\"{description}\">\n\
         <style>{css}</style>\n\
         </head>\n\
         <body>\n\
         <a class=\"skip\" href=\"#main\">Skip to content</a>\n\
         <header class=\"site\">\n\
           <a class=\"brand\" href=\"/\">Rume</a>\n\
           <nav aria-label=\"Site\"><a href=\"/docs\">Docs</a><a href=\"/search\">Search</a></nav>\n\
         </header>\n\
         <main id=\"main\">\n{body}\n</main>\n\
         <footer class=\"site\"><p>Rume is pre-1.0. The code is the source of truth.</p></footer>\n\
         </body>\n\
         </html>\n",
        title = escape_html(&title),
        description = escape_html(description),
        css = CSS,
        body = body,
    )
}

const CSS: &str = r#"
:root {
  color-scheme: light dark;
  --bg: #fdfdfc;
  --fg: #1b1b19;
  --muted: #5c5c57;
  --accent: #8a3b12;
  --line: #e2e1dc;
  --code-bg: #f3f2ee;
  --card: #f7f6f2;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #151513;
    --fg: #ecebe6;
    --muted: #a8a79f;
    --accent: #f0a273;
    --line: #34332e;
    --code-bg: #23221e;
    --card: #1d1c19;
  }
}
* { box-sizing: border-box; }
html { font-size: 100%; }
body {
  margin: 0;
  background: var(--bg);
  color: var(--fg);
  font: 1rem/1.65 ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
}
a { color: var(--accent); text-underline-offset: .18em; }
a:hover { text-decoration-thickness: .14em; }
a:focus-visible, button:focus-visible, input:focus-visible {
  outline: .18rem solid var(--accent);
  outline-offset: .15rem;
}
.skip {
  position: absolute;
  left: -100rem;
  top: 0;
  background: var(--bg);
  padding: .6rem 1rem;
  z-index: 10;
}
.skip:focus { left: 0; }
header.site, footer.site {
  display: flex;
  flex-wrap: wrap;
  align-items: baseline;
  justify-content: space-between;
  gap: 1rem;
  max-width: 62rem;
  margin: 0 auto;
  padding: 1rem 1.25rem;
}
header.site { border-bottom: 1px solid var(--line); }
footer.site { border-top: 1px solid var(--line); margin-top: 3rem; color: var(--muted); }
header.site nav { display: flex; gap: 1rem; }
.brand { font-weight: 700; font-size: 1.15rem; text-decoration: none; color: var(--fg); }
main { max-width: 62rem; margin: 0 auto; padding: 1.5rem 1.25rem 1rem; }
h1, h2, h3, h4, h5, h6 { line-height: 1.25; margin: 1.8em 0 .6em; }
h1 { margin-top: .8em; font-size: clamp(1.8rem, 4vw, 2.5rem); }
h2 { font-size: 1.45rem; }
h3 { font-size: 1.18rem; }
p, ul, ol, blockquote, table { margin: 0 0 1.1rem; }
.lede { color: var(--muted); font-size: 1.12rem; max-width: 46rem; }
.hero { padding: 1rem 0 1.5rem; }
.group { margin: 2rem 0; }
.pages { list-style: none; padding: 0; display: grid; gap: .9rem; grid-template-columns: repeat(auto-fill, minmax(17rem, 1fr)); }
.pages li { background: var(--card); border: 1px solid var(--line); border-radius: .55rem; padding: .9rem 1rem; }
.pages li p { margin: .35rem 0 0; color: var(--muted); font-size: .94rem; }
.pages li a { font-weight: 600; }
.search { display: flex; flex-wrap: wrap; gap: .5rem; align-items: center; margin: 1.2rem 0; }
.search label { flex-basis: 100%; font-weight: 600; }
.search input {
  flex: 1 1 16rem;
  min-width: 0;
  padding: .55rem .7rem;
  font: inherit;
  color: inherit;
  background: var(--bg);
  border: 1px solid var(--line);
  border-radius: .4rem;
}
.search button {
  padding: .55rem 1rem;
  font: inherit;
  font-weight: 600;
  color: var(--bg);
  background: var(--accent);
  border: 0;
  border-radius: .4rem;
  cursor: pointer;
}
.results { padding-left: 1.4rem; }
.results li { margin-bottom: 1rem; }
.results .heading { color: var(--muted); }
.snippet { color: var(--muted); margin: .25rem 0 0; }
.doc { display: grid; gap: 2rem; }
.toc { align-self: start; border: 1px solid var(--line); border-radius: .55rem; padding: .9rem 1rem; }
.toc h2 { font-size: .9rem; margin: 0 0 .5rem; text-transform: uppercase; letter-spacing: .06em; color: var(--muted); }
.toc ul { list-style: none; padding: 0; margin: 0; }
.toc li { margin: .25rem 0; }
.toc .level-3 { padding-left: 1rem; }
.toc .level-4 { padding-left: 2rem; }
@media (min-width: 60rem) {
  .doc { grid-template-columns: minmax(0, 1fr) 15rem; }
  .toc { order: 2; position: sticky; top: 1rem; }
}
code {
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: .92em;
  background: var(--code-bg);
  padding: .12em .35em;
  border-radius: .25rem;
}
pre {
  background: var(--code-bg);
  border: 1px solid var(--line);
  border-radius: .55rem;
  padding: 1rem;
  overflow-x: auto;
}
pre code { background: none; padding: 0; }
blockquote { border-left: .25rem solid var(--line); padding-left: 1rem; color: var(--muted); }
hr { border: 0; border-top: 1px solid var(--line); margin: 2rem 0; }
.table-wrap { overflow-x: auto; }
table { border-collapse: collapse; width: 100%; }
th, td { text-align: left; padding: .5rem .7rem; border-bottom: 1px solid var(--line); vertical-align: top; }
th { font-weight: 600; }
img { max-width: 100%; height: auto; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_docs_paths_and_rejects_traversal() {
        assert_eq!(
            normalize_doc_path("guides/routing").expect("slug"),
            "guides/routing"
        );
        assert_eq!(
            normalize_doc_path("docs/guides/routing.md").expect("slug"),
            "docs/guides/routing"
        );
        assert_eq!(normalize_doc_path("").expect("empty"), "");
        for path in [
            "../Cargo.toml",
            "guides/../../Cargo.toml",
            "%2e%2e/Cargo.toml",
            "/etc/passwd",
            "guides\\routing",
            ".env",
            "guides/.env",
            "guides\0routing",
        ] {
            assert!(normalize_doc_path(path).is_err(), "{path} must be rejected");
        }
    }
}
