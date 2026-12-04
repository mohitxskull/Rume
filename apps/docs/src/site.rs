//! Docs site state, route handlers, and accessible HTML layout.
//!
//! Versioned routing is a prefix over one checkout: `/docs/{version}/{path}`
//! currently serves the same `docs/` tree as `/docs/{path}`. The version set is
//! configuration (`RUME_DOCS_VERSIONS`), not a second content tree.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::config::DocsConfig;
use crate::docs_mcp::{DocPage, DocsError, DocsIndex, DocsMcpServer, HttpReply, doc_slug};
use axum::Router;
use axum::extract::{Extension, Path as AxumPath, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Version, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use futures_util::{StreamExt, stream};
use rume::RumeBuilder;
use rume_foundation::util::html::escape_html;
use serde::Deserialize;

use crate::markdown::render_markdown;

/// Version served when none is configured.
pub const DEFAULT_DOCS_VERSION: &str = "0.1";
/// Public origin used by `sitemap.xml` and `robots.txt`.
pub const DEFAULT_BASE_URL: &str = "https://rume.dev";
/// Upper bound for the concatenated `llms-full.txt` response.
const MAX_LLMS_FULL_BYTES: usize = 512 * 1024;
/// Interval between SSE keep-alive comments on the MCP GET stream.
const SSE_KEEP_ALIVE: Duration = Duration::from_secs(15);
/// Cache policy for generated agent-facing text (`llms.txt`, sitemap, robots).
const AGENT_TEXT_CACHE_CONTROL: &str = "public, max-age=300, must-revalidate";
/// Cache policy for Markdown representations of documentation pages.
const MARKDOWN_CACHE_CONTROL: &str = "public, max-age=60, must-revalidate";
/// Cache policy for HTML documentation pages, which change with each release.
const HTML_CACHE_CONTROL: &str = "no-cache";

/// Shared docs site state built from the repository's Markdown tree.
#[derive(Clone)]
pub struct DocsSite {
    index: Arc<DocsIndex>,
    versions: Arc<Vec<String>>,
    default_version: String,
    base_url: String,
}

impl DocsSite {
    /// Builds a documentation-only index from `root`.
    pub fn load(
        root: impl AsRef<Path>,
        version: impl Into<String>,
        sha: impl Into<String>,
    ) -> Result<Self, DocsError> {
        Ok(Self::from_index(DocsIndex::build_docs_only(
            root, version, sha,
        )?))
    }

    /// Wraps an already-built index.
    pub fn from_index(index: DocsIndex) -> Self {
        Self {
            index: Arc::new(index),
            versions: Arc::new(vec![DEFAULT_DOCS_VERSION.to_string()]),
            default_version: DEFAULT_DOCS_VERSION.to_string(),
            base_url: DEFAULT_BASE_URL.to_string(),
        }
    }

    /// Builds the shared index from `config` and wires version routing.
    pub fn from_config(config: &DocsConfig) -> Result<Self, DocsError> {
        Ok(Self::from_index(config.build_index()?)
            .with_versions(config.version_labels())
            .with_base_url(config.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL)))
    }

    /// The shared index backing pages and search.
    pub fn index(&self) -> &DocsIndex {
        &self.index
    }

    /// Sets the supported docs versions; the first entry becomes the default.
    ///
    /// Empty or unsafe entries are ignored. An empty set falls back to
    /// [`DEFAULT_DOCS_VERSION`].
    pub fn with_versions<I, S>(mut self, versions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let raw = versions
            .into_iter()
            .map(Into::into)
            .collect::<Vec<_>>()
            .join(",");
        let versions = parse_versions(Some(&raw));
        self.default_version = versions[0].clone();
        self.versions = Arc::new(versions);
        self
    }

    /// Applies a comma-separated `RUME_DOCS_VERSIONS` value.
    pub fn with_versions_env(self, raw: Option<&str>) -> Self {
        self.with_versions(parse_versions(raw))
    }

    /// Sets the public origin used in `sitemap.xml` and `robots.txt`.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let base_url = base_url.trim().trim_end_matches('/');
        self.base_url = if base_url.is_empty() {
            DEFAULT_BASE_URL.to_string()
        } else {
            base_url.to_string()
        };
        self
    }

    fn page(&self, slug: &str) -> Option<&DocPage> {
        self.index.docs.iter().find(|page| page.slug == slug)
    }

    /// The MCP server backed by this site's index.
    pub fn mcp(&self) -> DocsMcpServer {
        DocsMcpServer::from_shared(Arc::clone(&self.index))
    }

    /// Serves the stdio MCP transport over this site's index.
    pub async fn serve_stdio(&self) {
        crate::docs_mcp::run_stdio(&self.mcp()).await;
    }

    fn absolute_url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }
}

/// Parses a comma-separated version list, de-duplicating and dropping unsafe
/// values. Falls back to [`DEFAULT_DOCS_VERSION`] when nothing valid remains.
fn parse_versions(raw: Option<&str>) -> Vec<String> {
    let mut versions: Vec<String> = Vec::new();
    for candidate in raw.unwrap_or_default().split(',') {
        let candidate = candidate.trim();
        if !crate::config::valid_version(candidate)
            || versions.iter().any(|version| version == candidate)
        {
            continue;
        }
        versions.push(candidate.to_string());
    }
    if versions.is_empty() {
        versions.push(DEFAULT_DOCS_VERSION.to_string());
    }
    versions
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
        .route("/docs/mcp", get(mcp_get).post(mcp_post))
        .get("/docs/{*path}", doc_page)
        .get("/llms.txt", llms_txt)
        .get("/llms-full.txt", llms_full)
        .get("/sitemap.xml", sitemap)
        .get("/robots.txt", robots)
        .get("/search", search)
        .layer(Extension(site))
        .compression(rume::transport::CompressionConfig::new())
}

/// An Axum router for the docs site, used by tests and embedders.
pub fn router(site: DocsSite) -> Router {
    Router::new()
        .route("/", get(landing))
        .route("/docs", get(docs_index_page))
        .route("/docs/mcp", get(mcp_get).post(mcp_post))
        .route("/docs/{*path}", get(doc_page))
        .route("/llms.txt", get(llms_txt))
        .route("/llms-full.txt", get(llms_full))
        .route("/sitemap.xml", get(sitemap))
        .route("/robots.txt", get(robots))
        .route("/search", get(search))
        .layer(Extension(site))
        .layer(rume::transport::CompressionConfig::new().build_layer())
}

async fn landing(Extension(site): Extension<DocsSite>) -> Html<String> {
    let body = format!(
        "<section class=\"hero\"><h1>Rume documentation</h1>\
         <p class=\"lede\">Guides, concepts, and reference for the Rume Rust web framework.</p>\
         {}</section>{}",
        search_form(None),
        render_groups(&site, None, true),
    );
    Html(layout(
        &site,
        "Rume documentation",
        Some("Guides, concepts, and reference for the Rume Rust web framework."),
        &body,
        &site.default_version,
        "",
    ))
}

async fn docs_index_page(Extension(site): Extension<DocsSite>) -> Html<String> {
    Html(docs_index_html(&site, &site.default_version, None))
}

fn docs_index_html(site: &DocsSite, current: &str, link_version: Option<&str>) -> String {
    let body = format!(
        "<h1>Documentation</h1>\
         <p class=\"lede\">{} indexed pages, grouped by topic.</p>\
         <p class=\"version-note\">Serving version <strong>{}</strong>. \
         Every version prefix currently maps to the same <code>docs/</code> tree in this checkout.</p>{}",
        site.index.docs.len(),
        escape_html(current),
        render_groups(site, link_version, true),
    );
    layout(
        site,
        "Documentation",
        Some("Every Rume documentation page, grouped by topic."),
        &body,
        current,
        "",
    )
}

/// One resolved `/docs/...` request.
#[derive(Debug, PartialEq, Eq)]
enum DocRoute {
    /// Redirect to a canonical versioned path.
    Redirect(String),
    /// Serve `slug` under `version`.
    Page { version: String, slug: String },
    /// First segment looked like a version but is not configured.
    UnknownVersion(String),
}

async fn doc_page(
    Extension(site): Extension<DocsSite>,
    AxumPath(path): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let markdown = wants_markdown(&path, &headers);
    let route = match resolve_doc_route(site.versions.as_slice(), &site.default_version, &path) {
        Ok(route) => route,
        Err(()) => {
            return not_found(
                &site,
                StatusCode::BAD_REQUEST,
                "Invalid documentation path",
                "Paths must be relative and must not contain '..', hidden segments, or backslashes.",
            );
        }
    };

    match route {
        DocRoute::Redirect(location) => redirect(&location),
        DocRoute::UnknownVersion(version) => unknown_version_page(&site, &version),
        DocRoute::Page { version, slug } => {
            if slug.is_empty() {
                return Html(docs_index_html(&site, &version, Some(&version))).into_response();
            }
            let Some(page) = site.page(&slug) else {
                return not_found(
                    &site,
                    StatusCode::NOT_FOUND,
                    "Page not found",
                    "This page does not exist. Browse the documentation index instead.",
                );
            };
            if markdown {
                return markdown_page(page, &headers);
            }
            html_page(&site, page, &version, &headers)
        }
    }
}

fn html_page(site: &DocsSite, page: &DocPage, version: &str, headers: &HeaderMap) -> Response {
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

    cached_text_response(
        headers,
        "text/html; charset=utf-8",
        layout(site, title, description, &body, version, &page.slug),
        HTML_CACHE_CONTROL,
        true,
    )
}

fn markdown_page(page: &DocPage, headers: &HeaderMap) -> Response {
    let mut body = page.lines[page.body_start.min(page.lines.len())..].join("\n");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    cached_text_response(
        headers,
        "text/markdown; charset=utf-8",
        body,
        MARKDOWN_CACHE_CONTROL,
        true,
    )
}

/// Resolves a wildcard `/docs/...` path into a version, page, or redirect.
fn resolve_doc_route(
    versions: &[String],
    default_version: &str,
    raw: &str,
) -> Result<DocRoute, ()> {
    let raw = raw.trim().trim_start_matches('/');
    if raw.is_empty() {
        return Ok(DocRoute::Page {
            version: default_version.to_string(),
            slug: String::new(),
        });
    }

    let (first, rest) = raw.split_once('/').unwrap_or((raw, ""));
    validate_segment(first)?;

    if first == "latest" {
        let slug = normalize_doc_path(rest)?;
        let target = if slug.is_empty() {
            format!("/docs/{default_version}")
        } else {
            format!("/docs/{default_version}/{slug}")
        };
        return Ok(DocRoute::Redirect(target));
    }

    if versions.iter().any(|version| version == first) {
        return Ok(DocRoute::Page {
            version: first.to_string(),
            slug: normalize_doc_path(rest)?,
        });
    }

    if looks_like_version(first) {
        return Ok(DocRoute::UnknownVersion(first.to_string()));
    }

    Ok(DocRoute::Page {
        version: default_version.to_string(),
        slug: normalize_doc_path(raw)?,
    })
}

fn validate_segment(segment: &str) -> Result<(), ()> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.starts_with('.')
        || segment.contains(['\\', '\0'])
    {
        return Err(());
    }
    let lower = segment.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return Err(());
    }
    Ok(())
}

fn looks_like_version(segment: &str) -> bool {
    let segment = segment.strip_prefix('v').unwrap_or(segment);
    segment
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit())
}

fn wants_markdown(path: &str, headers: &HeaderMap) -> bool {
    path.trim_end().ends_with(".md") || accepts_media_type(headers, "text/markdown")
}

/// Whether `Accept` lists `media_type` with a non-zero quality.
fn accepts_media_type(headers: &HeaderMap, media_type: &str) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| {
            accept.split(',').any(|part| {
                let mut params = part.split(';');
                let media = params.next().unwrap_or_default().trim();
                if !media.eq_ignore_ascii_case(media_type) {
                    return false;
                }
                !params.any(|param| {
                    param
                        .trim()
                        .split_once('=')
                        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                        .and_then(|(_, value)| value.trim().parse::<f32>().ok())
                        .is_some_and(|quality| quality <= 0.0)
                })
            })
        })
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
        &site,
        "Search",
        Some("Search the Rume documentation."),
        &body,
        &site.default_version,
        "",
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

fn render_groups(site: &DocsSite, link_version: Option<&str>, with_descriptions: bool) -> String {
    let mut groups: BTreeMap<&str, Vec<&DocPage>> = BTreeMap::new();
    for page in &site.index.docs {
        let group = page
            .slug
            .split_once('/')
            .map(|(group, _)| group)
            .unwrap_or("");
        groups.entry(group).or_default().push(page);
    }

    let prefix = match link_version {
        Some(version) => format!("/docs/{version}/"),
        None => "/docs/".to_string(),
    };

    let mut out = String::new();
    for (group, pages) in groups {
        out.push_str("<section class=\"group\"><h2>");
        out.push_str(&escape_html(group_label(group)));
        out.push_str("</h2><ul class=\"pages\">");
        for page in pages {
            out.push_str("<li><a href=\"");
            out.push_str(&escape_html(&format!("{prefix}{}", page.slug)));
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

async fn llms_txt(Extension(site): Extension<DocsSite>, headers: HeaderMap) -> Response {
    let path = site.index.root.join("docs").join("llms.txt");
    match std::fs::read_to_string(path) {
        Ok(text) => cached_text_response(
            &headers,
            "text/plain; charset=utf-8",
            text,
            AGENT_TEXT_CACHE_CONTROL,
            false,
        ),
        Err(_) => not_found(
            &site,
            StatusCode::NOT_FOUND,
            "llms.txt not found",
            "This checkout does not ship docs/llms.txt.",
        ),
    }
}

async fn llms_full(Extension(site): Extension<DocsSite>, headers: HeaderMap) -> Response {
    let marker = "\n\n--- truncated at the llms-full.txt size bound ---\n";
    let mut out = String::from("# Rume documentation (full)\n\n");
    for page in &site.index.docs {
        let body = page.lines[page.body_start.min(page.lines.len())..]
            .join("\n")
            .trim()
            .to_string();
        let section = format!("\n\n===== {} =====\n\n{body}\n", page.path);
        if out.len() + section.len() + marker.len() > MAX_LLMS_FULL_BYTES {
            out.push_str(marker);
            break;
        }
        out.push_str(&section);
    }
    cached_text_response(
        &headers,
        "text/plain; charset=utf-8",
        out,
        AGENT_TEXT_CACHE_CONTROL,
        false,
    )
}

async fn sitemap(Extension(site): Extension<DocsSite>, headers: HeaderMap) -> Response {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    push_sitemap_url(&mut out, &site.absolute_url("/"));
    push_sitemap_url(&mut out, &site.absolute_url("/docs"));
    for version in site.versions.iter() {
        push_sitemap_url(&mut out, &site.absolute_url(&format!("/docs/{version}")));
        for page in &site.index.docs {
            push_sitemap_url(
                &mut out,
                &site.absolute_url(&format!("/docs/{version}/{}", page.slug)),
            );
        }
    }
    out.push_str("</urlset>\n");
    cached_text_response(
        &headers,
        "application/xml; charset=utf-8",
        out,
        AGENT_TEXT_CACHE_CONTROL,
        false,
    )
}

fn push_sitemap_url(out: &mut String, url: &str) {
    out.push_str("<url><loc>");
    out.push_str(&escape_html(url));
    out.push_str("</loc></url>\n");
}

async fn robots(Extension(site): Extension<DocsSite>, headers: HeaderMap) -> Response {
    let body = format!(
        "User-agent: *\n\
         Allow: /\n\
         \n\
         # Agents are welcome: /llms.txt, /llms-full.txt, and POST /docs/mcp.\n\
         Sitemap: {}\n",
        site.absolute_url("/sitemap.xml"),
    );
    cached_text_response(
        &headers,
        "text/plain; charset=utf-8",
        body,
        AGENT_TEXT_CACHE_CONTROL,
        false,
    )
}

async fn mcp_post(Extension(site): Extension<DocsSite>, body: String) -> Response {
    match site.mcp().handle_http(&body).await {
        HttpReply::Json(body) => json_response(StatusCode::OK, body),
        HttpReply::Accepted => StatusCode::ACCEPTED.into_response(),
        HttpReply::BadRequest(body) => json_response(StatusCode::BAD_REQUEST, body),
    }
}

/// MCP Streamable HTTP GET: an optional SSE stream for server messages.
///
/// The stream is stateless and bounded: it emits one `endpoint` event naming the
/// POST URL and then only keep-alive comments. No session id is issued or
/// retained because POST /docs/mcp is stateless. The stream owns its timer, so
/// dropping the response body (client disconnect) cancels it without a spawned
/// task.
async fn mcp_get(headers: HeaderMap, version: Version) -> Response {
    if !accepts_media_type(&headers, "text/event-stream") {
        return mcp_get_not_allowed();
    }

    let endpoint = Event::default().event("endpoint").data("/docs/mcp");
    let events = stream::iter([Ok::<_, Infallible>(endpoint)]).chain(stream::pending());
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(SSE_KEEP_ALIVE).text("keep-alive"))
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    if version <= Version::HTTP_11 {
        headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    }
    response
}

fn mcp_get_not_allowed() -> Response {
    let mut response = json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32600,
                "message": "GET on /docs/mcp requires Accept: text/event-stream; POST remains stateless."
            }
        })
        .to_string(),
    );
    let headers = response.headers_mut();
    headers.insert(header::ALLOW, HeaderValue::from_static("POST"));
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    response
}

/// Returns a content-derived weak ETag.
///
/// Weak validators are used because the same body may be served identity- or
/// content-encoded; `If-None-Match` compares them weakly regardless.
fn content_etag(body: &str) -> String {
    // FNV-1a: deterministic, dependency-free, and stable for the process lifetime.
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in body.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("W/\"{:x}-{:x}\"", body.len(), hash)
}

/// Weak comparison of `If-None-Match` against `etag`, per RFC 9110.
fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    if value.trim() == "*" {
        return true;
    }
    let etag = etag.trim_start_matches("W/");
    value
        .split(',')
        .any(|candidate| candidate.trim().trim_start_matches("W/") == etag)
}

/// A text response with `ETag`, `Cache-Control`, optional `Vary: Accept`, and
/// `304 Not Modified` handling for `If-None-Match`.
fn cached_text_response(
    request: &HeaderMap,
    content_type: &'static str,
    body: String,
    cache_control: &'static str,
    vary_accept: bool,
) -> Response {
    let etag = content_etag(&body);
    let mut response = if if_none_match(request, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        text_response(content_type, body)
    };
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if vary_accept {
        headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    }
    response
}

fn text_response(content_type: &'static str, body: String) -> Response {
    let mut response = body.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn json_response(status: StatusCode, body: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response()
}

fn redirect(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    let location =
        HeaderValue::from_str(location).unwrap_or_else(|_| HeaderValue::from_static("/docs"));
    response.headers_mut().insert(header::LOCATION, location);
    response
}

fn unknown_version_page(site: &DocsSite, requested: &str) -> Response {
    let mut list = String::from("<ul class=\"versions-list\">");
    for version in site.versions.iter() {
        list.push_str("<li><a href=\"/docs/");
        list.push_str(&escape_html(version));
        list.push_str("\">");
        list.push_str(&escape_html(version));
        list.push_str("</a></li>");
    }
    list.push_str("</ul>");
    let body = format!(
        "<h1>Unknown documentation version</h1>\
         <p class=\"lede\">Version <code>{}</code> is not served by this docs site.</p>\
         <p>Supported versions:</p>{list}\
         <p><a href=\"/docs\">Browse the default documentation</a></p>",
        escape_html(requested),
    );
    (
        StatusCode::NOT_FOUND,
        Html(layout(
            site,
            "Unknown documentation version",
            None,
            &body,
            &site.default_version,
            "",
        )),
    )
        .into_response()
}

fn not_found(site: &DocsSite, status: StatusCode, heading: &str, message: &str) -> Response {
    let body = format!(
        "<h1>{}</h1><p class=\"lede\">{}</p><p><a href=\"/docs\">Browse the documentation</a></p>",
        escape_html(heading),
        escape_html(message),
    );
    (
        status,
        Html(layout(
            site,
            heading,
            None,
            &body,
            &site.default_version,
            "",
        )),
    )
        .into_response()
}

fn version_selector(site: &DocsSite, current: &str, slug: &str) -> String {
    let mut out = String::from(
        "<nav class=\"versions\" aria-label=\"Documentation version\">\
         <span class=\"label\">Version</span><ul>",
    );
    for version in site.versions.iter() {
        let href = if slug.is_empty() {
            format!("/docs/{version}")
        } else {
            format!("/docs/{version}/{slug}")
        };
        out.push_str("<li><a href=\"");
        out.push_str(&escape_html(&href));
        out.push('"');
        if version == current {
            out.push_str(" aria-current=\"page\"");
        }
        out.push('>');
        out.push_str(&escape_html(version));
        out.push_str("</a></li>");
    }
    let latest = if slug.is_empty() {
        "/docs/latest".to_string()
    } else {
        format!("/docs/latest/{slug}")
    };
    out.push_str("<li><a href=\"");
    out.push_str(&escape_html(&latest));
    out.push_str("\">latest</a></li></ul></nav>");
    out
}

fn layout(
    site: &DocsSite,
    title: &str,
    description: Option<&str>,
    body: &str,
    current_version: &str,
    slug: &str,
) -> String {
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
           {versions}\n\
         </header>\n\
         <main id=\"main\">\n{body}\n</main>\n\
         <footer class=\"site\"><p>Rume is pre-1.0. The code is the source of truth.</p></footer>\n\
         </body>\n\
         </html>\n",
        title = escape_html(&title),
        description = escape_html(description),
        css = CSS,
        versions = version_selector(site, current_version, slug),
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
.versions { display: flex; flex-wrap: wrap; align-items: baseline; gap: .45rem; font-size: .9rem; color: var(--muted); }
.versions .label { font-weight: 600; }
.versions ul { display: flex; flex-wrap: wrap; gap: .45rem; list-style: none; margin: 0; padding: 0; }
.versions a[aria-current="page"] { font-weight: 700; text-decoration: none; }
.version-note { color: var(--muted); font-size: .94rem; }
.versions-list { display: flex; gap: 1rem; padding-left: 1.2rem; }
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

    #[test]
    fn content_etags_change_with_content_and_compare_weakly() {
        let etag = content_etag("hello");
        assert_eq!(etag, content_etag("hello"));
        assert_ne!(etag, content_etag("hello!"));

        let mut headers = HeaderMap::new();
        assert!(!if_none_match(&headers, &etag));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"other\", W/\"x\""),
        );
        assert!(!if_none_match(&headers, &etag));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(etag.trim_start_matches("W/")).expect("header"),
        );
        assert!(if_none_match(&headers, &etag));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match(&headers, &etag));
    }

    #[test]
    fn parses_version_lists_and_falls_back_to_the_default() {
        assert_eq!(parse_versions(None), [DEFAULT_DOCS_VERSION]);
        assert_eq!(parse_versions(Some("")), [DEFAULT_DOCS_VERSION]);
        assert_eq!(parse_versions(Some("0.2, 0.1,0.2")), ["0.2", "0.1"]);
        assert_eq!(
            parse_versions(Some("../etc, latest, 0.1")),
            ["0.1"],
            "unsafe version segments are ignored"
        );
    }

    #[test]
    fn resolves_versioned_latest_unknown_and_default_paths() {
        let versions = vec!["0.2".to_string(), "0.1".to_string()];
        assert_eq!(
            resolve_doc_route(&versions, "0.2", "guides/routing"),
            Ok(DocRoute::Page {
                version: "0.2".to_string(),
                slug: "guides/routing".to_string(),
            })
        );
        assert_eq!(
            resolve_doc_route(&versions, "0.2", "0.1/guides/routing.md"),
            Ok(DocRoute::Page {
                version: "0.1".to_string(),
                slug: "guides/routing".to_string(),
            })
        );
        assert_eq!(
            resolve_doc_route(&versions, "0.2", "latest/guides/routing"),
            Ok(DocRoute::Redirect("/docs/0.2/guides/routing".to_string()))
        );
        assert_eq!(
            resolve_doc_route(&versions, "0.2", "9.9/guides/routing"),
            Ok(DocRoute::UnknownVersion("9.9".to_string()))
        );
        assert!(resolve_doc_route(&versions, "0.2", "../Cargo.toml").is_err());
        assert!(resolve_doc_route(&versions, "0.2", "0.1/../../Cargo.toml").is_err());
    }
}
