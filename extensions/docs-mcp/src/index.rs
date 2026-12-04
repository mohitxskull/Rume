//! The in-memory docs/source index and its deterministic search.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use walkdir::{DirEntry, WalkDir};

use crate::error::DocsError;
use crate::frontmatter;
pub use crate::frontmatter::Frontmatter;

/// Maximum serialized size of one tool response.
pub const MAX_RESPONSE_BYTES: usize = 30 * 1024;
/// Maximum content bytes for one paginated read.
pub const MAX_CONTENT_BYTES: usize = 24 * 1024;
/// Maximum size of one indexed source file.
pub const MAX_SOURCE_FILE_BYTES: u64 = 1024 * 1024;
/// Default number of search hits.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
/// Maximum number of search hits.
pub const MAX_SEARCH_LIMIT: usize = 50;

/// Top-level paths the source tools may ever read when no allowlist is given.
pub const SOURCE_ALLOWLIST: &[&str] = &[
    "src",
    "crates",
    "workbench",
    "extensions",
    "apps",
    "Cargo.toml",
    "README.md",
    "SECURITY.md",
    "docs",
];

/// Configuration for building a [`DocsIndex`].
///
/// The defaults index docs plus allowlisted source. Projects with a different
/// layout set their own [`source_allowlist`](Self::source_allowlist), or use
/// [`docs_only`](Self::docs_only) to skip source indexing entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexConfig {
    include_sources: bool,
    source_allowlist: Vec<String>,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            include_sources: true,
            source_allowlist: SOURCE_ALLOWLIST.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

impl IndexConfig {
    /// Indexes documentation only, skipping source files and the crate map.
    pub fn docs_only() -> Self {
        Self {
            include_sources: false,
            ..Self::default()
        }
    }

    /// Includes source files again after [`docs_only`](Self::docs_only).
    pub fn with_sources(mut self) -> Self {
        self.include_sources = true;
        self
    }

    /// Replaces the top-level source allowlist.
    ///
    /// Only these paths (files or directories, relative to the repository
    /// root) can ever be read by the source tools.
    pub fn source_allowlist<I, S>(mut self, allowlist: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.source_allowlist = allowlist.into_iter().map(Into::into).collect();
        self
    }

    /// Whether source files and the crate map are indexed.
    pub fn includes_sources(&self) -> bool {
        self.include_sources
    }

    /// The configured top-level source allowlist.
    pub fn allowlist(&self) -> &[String] {
        &self.source_allowlist
    }
}

const DENIED_NAMES: &[&str] = &[
    ".git",
    "target",
    "plans",
    "prompts",
    ".agents",
    "node_modules",
    "AGENTS.md",
];

/// One heading-scoped section of a docs page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSection {
    /// Heading text (or the page title for the intro section).
    pub heading: String,
    /// GitHub-style anchor, deduplicated within the page.
    pub anchor: String,
    /// Heading level; `0` for the intro before the first heading.
    pub level: u8,
    /// First line, 1-based inclusive.
    pub start_line: usize,
    /// Last line, 1-based inclusive.
    pub end_line: usize,
}

/// One indexed Markdown page under `docs/`.
#[derive(Debug, Clone)]
pub struct DocPage {
    /// Path without the `docs/` prefix or `.md` suffix, e.g. `guides/routing`.
    pub slug: String,
    /// Canonical repository-relative path, e.g. `docs/guides/routing.md`.
    pub path: String,
    /// Frontmatter title, first `#` heading, or the slug.
    pub title: String,
    /// Parsed frontmatter.
    pub frontmatter: Frontmatter,
    /// 0-based line index where the Markdown body starts.
    pub body_start: usize,
    /// Raw page lines.
    pub lines: Vec<String>,
    /// Heading-scoped sections, in document order.
    pub sections: Vec<DocSection>,
}

impl DocPage {
    /// Text of one section, including its heading line.
    pub fn section_text(&self, section: &DocSection) -> String {
        lines_range(&self.lines, section.start_line, section.end_line)
    }
}

/// One indexed source file from the allowlist.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Repository-relative path, e.g. `crates/http/src/lib.rs`.
    pub path: String,
    /// Owning workspace crate, when the path is under one.
    pub crate_name: Option<String>,
    /// Raw file lines.
    pub lines: Vec<String>,
}

impl SourceFile {
    fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn lower(&self) -> String {
        self.text().to_lowercase()
    }
}

/// One workspace crate in the `crate_map` DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrateNode {
    /// Package name, e.g. `rume-http`.
    pub name: String,
    /// Workspace-relative directory, e.g. `crates/http`.
    pub path: String,
    /// One-line purpose from the package manifest.
    pub description: String,
    /// Workspace-internal dependencies.
    pub dependencies: Vec<String>,
}

/// One documentation version to serve: a label and the checkout that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionSource {
    /// Version label echoed in responses, e.g. `0.2.0`.
    pub label: String,
    /// Repository checkout containing this version's `docs/` and source tree.
    pub root: PathBuf,
}

impl VersionSource {
    /// Creates a version source from a label and checkout root.
    pub fn new(label: impl Into<String>, root: impl Into<PathBuf>) -> Self {
        Self {
            label: label.into(),
            root: root.into(),
        }
    }
}

/// The docs and source index for one repository checkout.
#[derive(Debug, Clone)]
pub struct VersionIndex {
    /// Canonical repository root.
    pub root: PathBuf,
    /// Rume version served by this index.
    pub version: String,
    /// Source identifier (git SHA or `unknown`).
    pub sha: String,
    /// Indexed docs pages, sorted by path.
    pub docs: Vec<DocPage>,
    /// Indexed source files, sorted by path.
    pub sources: Vec<SourceFile>,
    /// Workspace crate map, sorted by package name.
    pub crates: Vec<CrateNode>,
}

/// A set of versioned indexes with one default version.
///
/// Dereferences to the default [`VersionIndex`], so single-version callers can
/// keep reading `index.docs` or calling `index.search_docs(..)` directly.
///
/// Versions are indexed eagerly when the set is built. Each indexed file is
/// bounded by [`MAX_SOURCE_FILE_BYTES`] and only the [`SOURCE_ALLOWLIST`]
/// trees are read, so startup cost and memory stay linear in the number of
/// served checkouts.
///
/// ```no_run
/// use rume_docs_mcp::{DocsIndex, IndexConfig};
///
/// let index = DocsIndex::build_with_config(
///     "/path/to/repo",
///     "0.1.0",
///     "abc123",
///     &IndexConfig::docs_only(),
/// )
/// .expect("index the docs tree");
/// let _hits = index.search_docs("routing", 5);
/// ```
#[derive(Debug, Clone)]
pub struct DocsIndex {
    versions: BTreeMap<String, VersionIndex>,
    default_version: String,
}

impl DocsIndex {
    /// Builds a single-version index from `root`, indexing only allowlisted content.
    pub fn build(
        root: impl AsRef<Path>,
        version: impl Into<String>,
        sha: impl Into<String>,
    ) -> Result<Self, DocsError> {
        Self::build_with_config(root, version, sha, &IndexConfig::default())
    }

    /// Builds a documentation-only single-version index, skipping source files
    /// and the crate map.
    ///
    /// Used by the docs site, which only needs `docs/*.md` and the shared
    /// deterministic search in [`VersionIndex::search_docs`].
    pub fn build_docs_only(
        root: impl AsRef<Path>,
        version: impl Into<String>,
        sha: impl Into<String>,
    ) -> Result<Self, DocsError> {
        Self::build_with_config(root, version, sha, &IndexConfig::docs_only())
    }

    /// Builds a single-version index with an explicit [`IndexConfig`].
    pub fn build_with_config(
        root: impl AsRef<Path>,
        version: impl Into<String>,
        sha: impl Into<String>,
        config: &IndexConfig,
    ) -> Result<Self, DocsError> {
        let label = version.into();
        let index = VersionIndex::build_inner(root.as_ref(), label.clone(), sha.into(), config)?;
        Ok(Self {
            versions: BTreeMap::from([(label.clone(), index)]),
            default_version: label,
        })
    }

    /// Builds one index per version source, serving `default_label` when a
    /// request omits `version`.
    ///
    /// Every version is indexed eagerly; duplicate or empty labels are
    /// rejected, and `default_label` must name one of `sources`.
    pub fn from_versions<I>(sources: I, default_label: impl Into<String>) -> Result<Self, DocsError>
    where
        I: IntoIterator<Item = VersionSource>,
    {
        Self::from_versions_with_config(sources, default_label, &IndexConfig::default())
    }

    /// Builds one index per version source with an explicit [`IndexConfig`].
    pub fn from_versions_with_config<I>(
        sources: I,
        default_label: impl Into<String>,
        config: &IndexConfig,
    ) -> Result<Self, DocsError>
    where
        I: IntoIterator<Item = VersionSource>,
    {
        let default_label = default_label.into().trim().to_string();
        let mut versions = BTreeMap::new();
        for source in sources {
            let label = source.label.trim().to_string();
            if label.is_empty() {
                return Err(DocsError::InvalidParams(
                    "version label must not be empty".to_string(),
                ));
            }
            if versions.contains_key(&label) {
                return Err(DocsError::InvalidParams(format!(
                    "duplicate version label '{label}'"
                )));
            }
            let index = VersionIndex::build_inner(
                &source.root,
                label.clone(),
                "unknown".to_string(),
                config,
            )?;
            versions.insert(label, index);
        }
        if versions.is_empty() {
            return Err(DocsError::InvalidParams(
                "at least one version source is required".to_string(),
            ));
        }
        if !versions.contains_key(&default_label) {
            return Err(DocsError::VersionUnavailable {
                requested: default_label,
                available: versions.keys().cloned().collect(),
            });
        }
        Ok(Self {
            versions,
            default_version: default_label,
        })
    }

    /// Applies one source identifier to every version.
    pub fn set_sha(&mut self, sha: impl Into<String>) {
        let sha = sha.into();
        for version in self.versions.values_mut() {
            version.sha = sha.clone();
        }
    }

    /// The version served when a request omits `version`.
    pub fn default_version(&self) -> &str {
        &self.default_version
    }

    /// Every served version label, sorted.
    pub fn available_versions(&self) -> Vec<String> {
        self.versions.keys().cloned().collect()
    }

    /// Resolves an optional requested version to its index.
    ///
    /// `None` selects [`Self::default_version`]; an unknown label returns
    /// [`DocsError::VersionUnavailable`] with the served labels.
    pub fn resolve(&self, requested: Option<&str>) -> Result<&VersionIndex, DocsError> {
        let label = requested.unwrap_or(&self.default_version);
        self.versions
            .get(label)
            .ok_or_else(|| DocsError::VersionUnavailable {
                requested: label.to_string(),
                available: self.available_versions(),
            })
    }
}

impl Deref for DocsIndex {
    type Target = VersionIndex;

    fn deref(&self) -> &Self::Target {
        self.versions
            .get(&self.default_version)
            .expect("the default version is validated at construction")
    }
}

impl VersionIndex {
    fn build_inner(
        raw_root: &Path,
        version: String,
        sha: String,
        config: &IndexConfig,
    ) -> Result<Self, DocsError> {
        let root = raw_root.canonicalize().map_err(|error| {
            DocsError::Internal(format!(
                "cannot open repository root {}: {error}",
                raw_root.display()
            ))
        })?;
        if !root.is_dir() {
            return Err(DocsError::Internal(format!(
                "repository root {} is not a directory",
                root.display()
            )));
        }

        let crates = if config.includes_sources() {
            load_crates(&root)
        } else {
            Vec::new()
        };
        let docs = load_docs(&root)?;
        let sources = if config.includes_sources() {
            load_sources(&root, &crates, config.allowlist())
        } else {
            Vec::new()
        };

        Ok(Self {
            root,
            version,
            sha,
            docs,
            sources,
            crates,
        })
    }

    /// Base response fields shared by every tool result.
    pub fn response(&self, fields: Value) -> Value {
        let mut map = match fields {
            Value::Object(map) => map,
            other => {
                let mut map = serde_json::Map::new();
                map.insert("value".to_string(), other);
                map
            }
        };
        map.insert("version".to_string(), json!(self.version));
        map.insert("sha".to_string(), json!(self.sha));
        Value::Object(map)
    }

    /// Searches docs sections, ranking heading and title matches above body
    /// frequency. Ties break by path and line so results are deterministic.
    pub fn search_docs(&self, query: &str, limit: usize) -> Vec<Value> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let phrase = query.trim().to_lowercase();
        let mut hits: Vec<(i64, &DocPage, &DocSection)> = Vec::new();
        for page in &self.docs {
            for section in &page.sections {
                let score = score_doc(page, section, &terms, &phrase);
                if score > 0 {
                    hits.push((score, page, section));
                }
            }
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.path.cmp(&b.1.path))
                .then_with(|| a.2.start_line.cmp(&b.2.start_line))
        });
        hits.truncate(limit);
        hits.into_iter()
            .map(|(score, page, section)| {
                json!({
                    "path": page.path,
                    "location": format!("{}#{}", page.path, section.anchor),
                    "title": page.title,
                    "heading": section.heading,
                    "anchor": section.anchor,
                    "line": section.start_line,
                    "score": score,
                    "snippet": snippet(&page.section_text(section), &terms),
                    "summary": page.frontmatter.summary,
                })
            })
            .collect()
    }

    /// Searches source files, optionally restricted to one crate.
    pub fn search_source(
        &self,
        query: &str,
        crate_filter: Option<&str>,
        limit: usize,
    ) -> Vec<Value> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let phrase = query.trim().to_lowercase();
        let mut hits: Vec<(i64, Value)> = Vec::new();
        for file in &self.sources {
            if let Some(filter) = crate_filter
                && !crate_matches(file, filter)
            {
                continue;
            }
            let lower = file.lower();
            let path_lower = file.path.to_lowercase();
            let mut score = 0_i64;
            for term in &terms {
                if path_lower.contains(term) {
                    score += 10;
                }
                score += (lower.matches(term.as_str()).count().min(50) as i64) * 2;
            }
            if score == 0 {
                continue;
            }
            if lower.contains(&phrase) {
                score += 10;
            }
            let line = file
                .lines
                .iter()
                .position(|line| {
                    let line = line.to_lowercase();
                    terms.iter().any(|term| line.contains(term))
                })
                .map(|index| index + 1)
                .unwrap_or(1);
            let snippet = snippet(&file.text(), &terms);
            hits.push((
                score,
                json!({
                    "path": file.path,
                    "location": format!("{}:{}", file.path, line),
                    "crate": file.crate_name,
                    "line": line,
                    "score": score,
                    "snippet": snippet,
                }),
            ));
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                a.1["path"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(b.1["path"].as_str().unwrap_or_default())
            })
        });
        hits.truncate(limit);
        hits.into_iter().map(|(_, hit)| hit).collect()
    }

    /// Reads a docs page, optionally scoped to a heading subtree, paginated.
    pub fn read_doc(
        &self,
        raw_path: &str,
        heading: Option<&str>,
        page: usize,
    ) -> Result<Value, DocsError> {
        if page == 0 {
            return Err(DocsError::InvalidParams(
                "'page' is 1-based (pass 1 for the first page)".to_string(),
            ));
        }
        let doc = self.doc_page(raw_path)?;
        let (content, heading_out) = match heading {
            Some(query) => {
                let index = find_section(&doc.sections, query).ok_or_else(|| {
                    let mut available: Vec<&str> = doc
                        .sections
                        .iter()
                        .take(20)
                        .map(|section| section.heading.as_str())
                        .collect();
                    if doc.sections.len() > available.len() {
                        available.push("…");
                    }
                    DocsError::NotFound(format!(
                        "heading '{query}' in {} (available: {})",
                        doc.path,
                        available.join(" | ")
                    ))
                })?;
                let section = &doc.sections[index];
                let mut end = section.end_line;
                if section.level > 0 {
                    for next in &doc.sections[index + 1..] {
                        if next.level <= section.level {
                            break;
                        }
                        end = next.end_line;
                    }
                }
                (
                    lines_range(&doc.lines, section.start_line, end),
                    Some(section.heading.clone()),
                )
            }
            None => (
                lines_range(&doc.lines, doc.body_start + 1, doc.lines.len()),
                None,
            ),
        };

        let pages = paginate(&content, MAX_CONTENT_BYTES);
        let total_pages = pages.len();
        if page > total_pages {
            return Err(DocsError::InvalidParams(format!(
                "page {page} out of range (1..={total_pages})"
            )));
        }
        let truncated = total_pages > 1;
        let next_page = (page < total_pages).then_some(page + 1);
        Ok(self.response(json!({
            "path": doc.path,
            "location": doc.path,
            "title": doc.title,
            "heading": heading_out,
            "page": page,
            "pages": total_pages,
            "next_page": next_page,
            "content": pages[page - 1],
            "truncated": truncated,
        })))
    }

    /// Reads a line range from an indexed source file, with line numbers.
    pub fn read_source(
        &self,
        raw_path: &str,
        start: Option<usize>,
        end: Option<usize>,
    ) -> Result<Value, DocsError> {
        let file = self.source_file(raw_path)?;
        let total = file.lines.len();
        if total == 0 {
            return Ok(self.response(json!({
                "path": file.path,
                "crate": file.crate_name,
                "start": 1,
                "end": 0,
                "total_lines": 0,
                "content": "",
                "truncated": false,
                "next_start": null,
            })));
        }
        let start = start.unwrap_or(1).max(1);
        if start > total {
            return Err(DocsError::InvalidParams(format!(
                "start {start} is past the end of {} ({total} lines)",
                file.path
            )));
        }
        let end = end.unwrap_or((start + 400 - 1).min(total)).min(total);
        if end < start {
            return Err(DocsError::InvalidParams(format!(
                "end {end} is before start {start}"
            )));
        }

        let mut content = String::new();
        let mut selected_end = start - 1;
        for number in start..=end {
            let rendered = format!("{number}: {}\n", file.lines[number - 1]);
            if content.len() + rendered.len() > MAX_CONTENT_BYTES {
                break;
            }
            content.push_str(&rendered);
            selected_end = number;
        }
        let mut truncated = selected_end < end;
        if selected_end < start {
            // A single line larger than the cap: return a bounded prefix.
            let line = &file.lines[start - 1];
            let chunk = truncate_chars(line, MAX_CONTENT_BYTES.saturating_sub(16));
            content = format!("{start}: {chunk}…\n");
            selected_end = start;
            truncated = true;
        }
        let next_start = (selected_end < total).then_some(selected_end + 1);
        Ok(self.response(json!({
            "path": file.path,
            "location": format!("{}:{}", file.path, start),
            "crate": file.crate_name,
            "start": start,
            "end": selected_end,
            "requested_end": end,
            "total_lines": total,
            "content": content,
            "truncated": truncated,
            "next_start": next_start,
        })))
    }

    /// Lists docs pages, optionally filtered by slug prefix.
    pub fn list_docs(&self, prefix: Option<&str>) -> Result<Value, DocsError> {
        let prefix = match prefix {
            Some(prefix) => Some(normalize_doc_prefix(prefix, &self.root)?),
            None => None,
        };
        let docs: Vec<Value> = self
            .docs
            .iter()
            .filter(|page| {
                prefix
                    .as_ref()
                    .is_none_or(|prefix| page.slug.starts_with(prefix))
            })
            .map(|page| {
                json!({
                    "path": page.path,
                    "slug": page.slug,
                    "title": page.title,
                    "description": page.frontmatter.description,
                    "tags": page.frontmatter.tags,
                    "crate": page.frontmatter.crate_name,
                    "capability": page.frontmatter.capability,
                    "docs_version": page.frontmatter.version,
                    "summary": page.frontmatter.summary,
                })
            })
            .collect();
        let total = docs.len();
        let mut value = self.response(json!({
            "prefix": prefix,
            "total": total,
            "docs": docs,
        }));
        finish(&mut value, &["docs"]);
        value["returned"] = json!(array_len(&value, "docs"));
        Ok(value)
    }

    /// Lists indexed source files, optionally filtered by path prefix.
    pub fn list_source(&self, prefix: Option<&str>) -> Result<Value, DocsError> {
        let prefix = match prefix {
            Some(prefix) => Some(normalize_input_path(prefix, &self.root)?),
            None => None,
        };
        let files: Vec<Value> = self
            .sources
            .iter()
            .filter(|file| {
                prefix
                    .as_ref()
                    .is_none_or(|prefix| file.path.starts_with(prefix))
            })
            .map(|file| {
                json!({
                    "path": file.path,
                    "crate": file.crate_name,
                    "lines": file.lines.len(),
                    "bytes": file.lines.iter().map(|line| line.len() + 1).sum::<usize>(),
                })
            })
            .collect();
        let total = files.len();
        let mut value = self.response(json!({
            "prefix": prefix,
            "total": total,
            "files": files,
        }));
        finish(&mut value, &["files"]);
        value["returned"] = json!(array_len(&value, "files"));
        Ok(value)
    }

    /// Greps docs page lines with optional path filters and context.
    pub fn grep_docs(
        &self,
        pattern: &str,
        paths: &[String],
        context: usize,
    ) -> Result<Value, DocsError> {
        let needle = require_pattern(pattern)?;
        let context = context.min(5);
        let filters = paths
            .iter()
            .map(|path| normalize_doc_prefix(path, &self.root))
            .collect::<Result<Vec<_>, _>>()?;
        let mut matches = Vec::new();
        for page in &self.docs {
            if !filters.is_empty() && !filters.iter().any(|filter| page.slug.starts_with(filter)) {
                continue;
            }
            for (index, line) in page.lines.iter().enumerate() {
                if index < page.body_start || !line.to_lowercase().contains(&needle) {
                    continue;
                }
                matches.push(json!({
                    "path": page.path,
                    "location": format!("{}:{}", page.path, index + 1),
                    "line": index + 1,
                    "heading": heading_at(page, index),
                    "text": line,
                    "before": context_lines(&page.lines, index, context, true),
                    "after": context_lines(&page.lines, index, context, false),
                }));
            }
        }
        let total = matches.len();
        let mut value = self.response(json!({
            "pattern": pattern,
            "context": context,
            "total": total,
            "matches": matches,
        }));
        finish(&mut value, &["matches"]);
        value["returned"] = json!(array_len(&value, "matches"));
        Ok(value)
    }

    /// Greps source lines with optional path/crate filters and context.
    pub fn grep_source(
        &self,
        pattern: &str,
        paths: &[String],
        context: usize,
    ) -> Result<Value, DocsError> {
        let needle = require_pattern(pattern)?;
        let context = context.min(5);
        let filters = paths
            .iter()
            .map(|path| normalize_input_path(path, &self.root))
            .collect::<Result<Vec<_>, _>>()?;
        let mut matches = Vec::new();
        for file in &self.sources {
            if !filters.is_empty()
                && !filters.iter().any(|filter| {
                    file.path.starts_with(filter)
                        || file
                            .crate_name
                            .as_deref()
                            .is_some_and(|name| name == filter)
                })
            {
                continue;
            }
            for (index, line) in file.lines.iter().enumerate() {
                if !line.to_lowercase().contains(&needle) {
                    continue;
                }
                matches.push(json!({
                    "path": file.path,
                    "location": format!("{}:{}", file.path, index + 1),
                    "crate": file.crate_name,
                    "line": index + 1,
                    "text": line,
                    "before": context_lines(&file.lines, index, context, true),
                    "after": context_lines(&file.lines, index, context, false),
                }));
            }
        }
        let total = matches.len();
        let mut value = self.response(json!({
            "pattern": pattern,
            "context": context,
            "total": total,
            "matches": matches,
        }));
        finish(&mut value, &["matches"]);
        value["returned"] = json!(array_len(&value, "matches"));
        Ok(value)
    }

    /// Returns the workspace crate DAG with one-line purposes.
    pub fn crate_map(&self) -> Value {
        let crates: Vec<Value> = self.crates.iter().map(|krate| json!(krate)).collect();
        let mut value = self.response(json!({
            "count": crates.len(),
            "crates": crates,
        }));
        finish(&mut value, &["crates"]);
        value["count"] = json!(array_len(&value, "crates"));
        value
    }

    /// Explains a compiler-style error by searching docs, source, and hints.
    pub fn explain_error(&self, message: &str) -> Result<Value, DocsError> {
        let error_code = extract_error_code(message);
        let primary = error_code.as_deref().unwrap_or(message);
        let mut docs = self.search_docs(primary, 5);
        let mut source = self.search_source(primary, None, 5);
        if primary != message {
            if docs.is_empty() {
                docs = self.search_docs(message, 5);
            }
            if source.is_empty() {
                source = self.search_source(message, None, 5);
            }
        }
        let mut hints = Vec::new();
        if let Some(code) = &error_code
            && let Some(hint) = rustc_hint(code)
        {
            hints.push(hint.to_string());
        }
        for line in message.lines() {
            let line = line.trim();
            if line.starts_with("help:") || line.starts_with("note:") {
                hints.push(line.to_string());
            }
        }
        let mut value = self.response(json!({
            "message": message,
            "error_code": error_code,
            "docs": docs,
            "source": source,
            "hints": hints,
        }));
        finish(&mut value, &["source", "docs", "hints"]);
        Ok(value)
    }

    fn doc_page(&self, raw_path: &str) -> Result<&DocPage, DocsError> {
        let normalized = normalize_input_path(raw_path, &self.root)?;
        reject_denied(&normalized)?;
        let slug = doc_slug(&normalized);
        self.docs
            .iter()
            .find(|page| page.slug == slug || page.path == normalized)
            .ok_or_else(|| DocsError::NotFound(format!("docs page '{raw_path}' (try list_docs)")))
    }

    fn source_file(&self, raw_path: &str) -> Result<&SourceFile, DocsError> {
        let normalized = normalize_input_path(raw_path, &self.root)?;
        reject_denied(&normalized)?;
        if !path_allowlisted(&normalized) {
            return Err(DocsError::PathNotAllowed(format!(
                "'{raw_path}' is outside the source allowlist"
            )));
        }
        self.sources
            .iter()
            .find(|file| file.path == normalized)
            .ok_or_else(|| {
                DocsError::NotFound(format!(
                    "source file '{raw_path}' is not indexed (try list_source)"
                ))
            })
    }
}

fn load_docs(root: &Path) -> Result<Vec<DocPage>, DocsError> {
    let docs_dir = root.join("docs");
    if !docs_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut pages = Vec::new();
    for entry in WalkDir::new(&docs_dir)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !is_denied(entry))
    {
        let entry = entry.map_err(|error| DocsError::Internal(format!("walk docs: {error}")))?;
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|ext| ext.to_str()) != Some("md")
        {
            continue;
        }
        let Some(text) = read_text_file(entry.path()) else {
            continue;
        };
        let path = relative_path(root, entry.path());
        pages.push(build_doc_page(path, &text));
    }
    pages.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(pages)
}

fn load_sources(root: &Path, crates: &[CrateNode], allowlist: &[String]) -> Vec<SourceFile> {
    let mut sources = Vec::new();
    for allowed in allowlist {
        let path = root.join(allowed);
        if path.is_file() {
            if let Some(text) = read_text_file(&path) {
                sources.push(SourceFile {
                    path: (*allowed).to_string(),
                    crate_name: None,
                    lines: text.lines().map(str::to_string).collect(),
                });
            }
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&path)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| !is_denied(entry))
        {
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_file() {
                continue;
            }
            let Some(text) = read_text_file(entry.path()) else {
                continue;
            };
            let relative = relative_path(root, entry.path());
            sources.push(SourceFile {
                path: relative.clone(),
                crate_name: crate_for_path(&relative, crates),
                lines: text.lines().map(str::to_string).collect(),
            });
        }
    }
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    sources.dedup_by(|a, b| a.path == b.path);
    sources
}

fn load_crates(root: &Path) -> Vec<CrateNode> {
    let Ok(text) = fs::read_to_string(root.join("Cargo.toml")) else {
        return Vec::new();
    };
    let Ok(value) = toml::from_str::<toml::Value>(&text) else {
        return Vec::new();
    };
    let members: Vec<String> = value
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(toml::Value::as_array)
        .map(|members| {
            members
                .iter()
                .filter_map(|member| member.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut crates = Vec::new();
    for member in members {
        let Ok(text) = fs::read_to_string(root.join(&member).join("Cargo.toml")) else {
            continue;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        let Some(package) = value.get("package") else {
            continue;
        };
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        let description = package
            .get("description")
            .and_then(toml::Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut dependencies = BTreeSet::new();
        for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let Some(deps) = value.get(table).and_then(toml::Value::as_table) else {
                continue;
            };
            for (dependency, spec) in deps {
                let internal = dependency == "rume"
                    || dependency.starts_with("rume-")
                    || spec.get("path").is_some();
                if internal {
                    dependencies.insert(dependency.clone());
                }
            }
        }
        crates.push(CrateNode {
            name: name.to_string(),
            path: member,
            description,
            dependencies: dependencies.into_iter().collect(),
        });
    }
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    crates
}

fn build_doc_page(path: String, text: &str) -> DocPage {
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let (frontmatter, body_start) = frontmatter::parse(&lines);
    let slug = doc_slug(&path);
    let title = frontmatter
        .title
        .clone()
        .or_else(|| first_heading(&lines, body_start))
        .unwrap_or_else(|| slug.clone());
    let sections = split_sections(&lines, body_start, &title);
    DocPage {
        slug,
        path,
        title,
        frontmatter,
        body_start,
        lines,
        sections,
    }
}

fn first_heading(lines: &[String], body_start: usize) -> Option<String> {
    heading_lines(lines, body_start)
        .into_iter()
        .find(|(_, level, _)| *level == 1)
        .or_else(|| heading_lines(lines, body_start).into_iter().next())
        .map(|(_, _, text)| text)
}

fn split_sections(lines: &[String], body_start: usize, page_title: &str) -> Vec<DocSection> {
    let headings = heading_lines(lines, body_start);
    let mut sections = Vec::new();

    let first = headings
        .first()
        .map(|(line, _, _)| *line)
        .unwrap_or(lines.len());
    if body_start < first
        && lines[body_start..first]
            .iter()
            .any(|line| !line.trim().is_empty())
    {
        sections.push(DocSection {
            heading: page_title.to_string(),
            anchor: slugify(page_title),
            level: 0,
            start_line: body_start + 1,
            end_line: first.max(body_start + 1),
        });
    }

    let mut used: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (index, (line, level, heading)) in headings.iter().enumerate() {
        let end = headings
            .get(index + 1)
            .map(|(line, _, _)| *line)
            .unwrap_or(lines.len());
        let base = slugify(heading);
        let count = used.entry(base.clone()).or_insert(0);
        let anchor = if *count == 0 {
            base.clone()
        } else {
            format!("{base}-{count}")
        };
        *count += 1;
        sections.push(DocSection {
            heading: heading.clone(),
            anchor,
            level: *level,
            start_line: line + 1,
            end_line: end.max(line + 1),
        });
    }
    sections
}

fn heading_lines(lines: &[String], body_start: usize) -> Vec<(usize, u8, String)> {
    let mut headings = Vec::new();
    let mut fence: Option<String> = None;
    for (index, line) in lines.iter().enumerate().skip(body_start) {
        let trimmed = line.trim_start();
        if let Some(marker) = &fence {
            if trimmed.starts_with(marker.as_str()) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fence = Some(trimmed.chars().take(3).collect());
            continue;
        }
        if let Some((level, text)) = parse_heading(trimmed) {
            headings.push((index, level, text));
        }
    }
    headings
}

fn parse_heading(line: &str) -> Option<(u8, String)> {
    let hashes = line
        .chars()
        .take_while(|character| *character == '#')
        .count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    if text.is_empty() {
        None
    } else {
        Some((hashes as u8, text.to_string()))
    }
}

/// GitHub-style heading anchor.
pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut separator = false;
    for character in text.chars() {
        if character.is_alphanumeric() {
            if separator && !out.is_empty() {
                out.push('-');
            }
            separator = false;
            out.extend(character.to_lowercase());
        } else {
            separator = true;
        }
    }
    out
}

fn find_section(sections: &[DocSection], query: &str) -> Option<usize> {
    let query = query.trim().trim_start_matches('#').trim().to_lowercase();
    if query.is_empty() {
        return None;
    }
    let anchor = slugify(&query);
    sections
        .iter()
        .position(|section| section.heading.to_lowercase() == query)
        .or_else(|| sections.iter().position(|section| section.anchor == anchor))
        .or_else(|| {
            sections
                .iter()
                .position(|section| section.heading.to_lowercase().contains(&query))
        })
}

fn score_doc(page: &DocPage, section: &DocSection, terms: &[String], phrase: &str) -> i64 {
    let heading = section.heading.to_lowercase();
    let title = page.title.to_lowercase();
    let tags = page.frontmatter.tags.join(" ").to_lowercase();
    let summary = page
        .frontmatter
        .summary
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let body = page.section_text(section).to_lowercase();
    let mut score = 0_i64;
    for term in terms {
        if heading.contains(term.as_str()) {
            score += 12;
        }
        if title.contains(term.as_str()) {
            score += 8;
        }
        if tags.contains(term.as_str()) {
            score += 6;
        }
        if summary.contains(term.as_str()) {
            score += 5;
        }
        score += (body.matches(term.as_str()).count().min(20) as i64).max(0);
    }
    if !phrase.is_empty() {
        if heading.contains(phrase) {
            score += 10;
        }
        if body.contains(phrase) {
            score += 5;
        }
    }
    score
}

fn query_terms(query: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut terms = Vec::new();
    for term in query
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
    {
        if seen.insert(term.clone()) {
            terms.push(term);
        }
    }
    terms
}

fn snippet(text: &str, terms: &[String]) -> String {
    let lower = text.to_lowercase();
    let byte_position = terms.iter().filter_map(|term| lower.find(term)).min();
    let characters: Vec<char> = text.chars().collect();
    let center = byte_position
        .map(|position| lower[..position].chars().count())
        .unwrap_or(0)
        .min(characters.len());
    let start = center.saturating_sub(60);
    let end = (start + 160).min(characters.len());
    let mut out: String = characters[start..end].iter().collect();
    out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        out.insert(0, '…');
    }
    if end < characters.len() {
        out.push('…');
    }
    out
}

fn heading_at(page: &DocPage, line_index: usize) -> Option<&str> {
    let line = line_index + 1;
    page.sections
        .iter()
        .rev()
        .find(|section| section.start_line <= line && line <= section.end_line)
        .map(|section| section.heading.as_str())
}

fn context_lines(lines: &[String], index: usize, context: usize, before: bool) -> Vec<String> {
    if context == 0 {
        return Vec::new();
    }
    if before {
        let start = index.saturating_sub(context);
        lines[start..index].to_vec()
    } else {
        let end = (index + context + 1).min(lines.len());
        lines[index + 1..end].to_vec()
    }
}

fn require_pattern(pattern: &str) -> Result<String, DocsError> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err(DocsError::InvalidParams(
            "'pattern' must not be empty".to_string(),
        ));
    }
    Ok(trimmed.to_lowercase())
}

fn paginate(content: &str, max_bytes: usize) -> Vec<String> {
    let mut pages = Vec::new();
    let mut current = String::new();
    for line in content.lines() {
        if !current.is_empty() && current.len() + line.len() + 1 > max_bytes {
            pages.push(std::mem::take(&mut current));
        }
        if line.len() > max_bytes {
            for chunk in split_chars(line, max_bytes) {
                pages.push(chunk);
            }
            continue;
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        pages.push(current);
    }
    if pages.is_empty() {
        pages.push(String::new());
    }
    pages
}

fn split_chars(text: &str, max_bytes: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if current.len() + character.len_utf8() > max_bytes && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn truncate_chars(text: &str, max_bytes: usize) -> &str {
    let mut end = 0;
    for (index, character) in text.char_indices() {
        if index + character.len_utf8() > max_bytes {
            break;
        }
        end = index + character.len_utf8();
    }
    &text[..end]
}

fn lines_range(lines: &[String], start: usize, end: usize) -> String {
    if start == 0 || start > end || start > lines.len() {
        return String::new();
    }
    let end = end.min(lines.len());
    lines[start - 1..end].join("\n")
}

fn normalize_input_path(raw: &str, root: &Path) -> Result<String, DocsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DocsError::PathNotAllowed("empty path".to_string()));
    }
    if trimmed.contains('\0') {
        return Err(DocsError::PathNotAllowed(
            "path contains a NUL byte".to_string(),
        ));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        let canonical = path.canonicalize().map_err(|_| {
            DocsError::PathNotAllowed(format!("absolute path does not exist: {trimmed}"))
        })?;
        let root = root.canonicalize().map_err(|error| {
            DocsError::Internal(format!("cannot canonicalize repository root: {error}"))
        })?;
        let relative = canonical.strip_prefix(&root).map_err(|_| {
            DocsError::PathNotAllowed(format!(
                "absolute path is outside the repository: {trimmed}"
            ))
        })?;
        return Ok(relative.to_string_lossy().replace('\\', "/"));
    }
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(DocsError::PathNotAllowed(format!(
                    "'{trimmed}' contains '..'"
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(DocsError::PathNotAllowed(format!(
                    "'{trimmed}' must be repository-relative"
                )));
            }
            _ => {}
        }
    }
    let normalized = trimmed.trim_start_matches("./").replace('\\', "/");
    if normalized.split('/').any(|component| component == "..") {
        return Err(DocsError::PathNotAllowed(format!(
            "'{trimmed}' contains '..'"
        )));
    }
    Ok(normalized)
}

fn normalize_doc_prefix(raw: &str, root: &Path) -> Result<String, DocsError> {
    let normalized = normalize_input_path(raw, root)?;
    reject_denied(&normalized)?;
    Ok(doc_slug(&normalized))
}

fn reject_denied(path: &str) -> Result<(), DocsError> {
    for component in path.split('/') {
        if DENIED_NAMES.contains(&component)
            || component.starts_with(".env")
            || (component.starts_with('.') && component != "." && component != "..")
        {
            return Err(DocsError::PathNotAllowed(format!(
                "'{path}' touches denied path '{component}'"
            )));
        }
    }
    Ok(())
}

fn path_allowlisted(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or(path);
    SOURCE_ALLOWLIST.contains(&first)
}

/// Converts a docs path (`docs/guides/routing.md` or `guides/routing`) to a slug.
pub fn doc_slug(path: &str) -> String {
    let mut path = path.trim_start_matches("./");
    if let Some(rest) = path.strip_prefix("docs/") {
        path = rest;
    }
    let path = path.strip_suffix(".md").unwrap_or(path);
    path.trim_end_matches('/').to_string()
}

fn is_denied(entry: &DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    if name.starts_with('.') {
        return true;
    }
    if entry.file_type().is_dir() {
        return DENIED_NAMES.contains(&name.as_ref());
    }
    DENIED_NAMES.contains(&name.as_ref()) || name.starts_with(".env")
}

fn read_text_file(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_SOURCE_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn crate_for_path(path: &str, crates: &[CrateNode]) -> Option<String> {
    for krate in crates {
        if path == krate.path || path.starts_with(&format!("{}/", krate.path)) {
            return Some(krate.name.clone());
        }
    }
    for (prefix, label) in [("crates/", "crate"), ("workbench/", "workbench")] {
        if let Some(rest) = path.strip_prefix(prefix)
            && let Some(name) = rest.split('/').next()
        {
            return Some(format!("{label}:{name}"));
        }
    }
    None
}

fn crate_matches(file: &SourceFile, filter: &str) -> bool {
    file.crate_name
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(filter))
        || file.path.starts_with(&format!("crates/{filter}/"))
        || file.path.starts_with(&format!("workbench/{filter}/"))
}

fn extract_error_code(message: &str) -> Option<String> {
    message
        .split(|character: char| !character.is_ascii_alphanumeric())
        .find(|token| {
            token.len() == 5
                && token.starts_with('E')
                && token[1..]
                    .chars()
                    .all(|character| character.is_ascii_digit())
        })
        .map(str::to_uppercase)
}

fn rustc_hint(code: &str) -> Option<&'static str> {
    match code {
        "E0106" => Some(
            "E0106: a function signature is missing a lifetime; name the lifetime or return an owned value.",
        ),
        "E0277" => Some(
            "E0277: a trait bound is not satisfied; check the expected trait, the type you passed, and any missing `#[derive(...)]` or impl.",
        ),
        "E0308" => Some(
            "E0308: mismatched types; the expected and found types differ. Check `?` conversions, `&str` vs `String`, and integer widths.",
        ),
        "E0432" => Some(
            "E0432: unresolved import; check the crate feature that gates the item and the path spelling in your `use`.",
        ),
        "E0433" => Some(
            "E0433: failed to resolve a crate or module; add the dependency or fix the module path.",
        ),
        "E0499" => Some(
            "E0499: two mutable borrows of the same value; scope one borrow or restructure to borrow sequentially.",
        ),
        "E0502" => Some(
            "E0502: cannot borrow as mutable while also borrowed as immutable; clone or end the immutable borrow first.",
        ),
        "E0515" => {
            Some("E0515: returning a reference to a local value; return the owned value instead.")
        }
        "E0599" => Some(
            "E0599: no method or associated item found; check the trait is in scope and the type features are enabled.",
        ),
        _ => None,
    }
}

/// Enforces the 30 KB cap by trimming arrays in `keys` order.
fn enforce_cap(value: &mut Value, keys: &[&str]) -> bool {
    let mut truncated = false;
    loop {
        if json_len(value) <= MAX_RESPONSE_BYTES {
            break;
        }
        let mut trimmed = false;
        for key in keys {
            if let Some(array) = value.get_mut(*key).and_then(Value::as_array_mut)
                && array.pop().is_some()
            {
                trimmed = true;
                truncated = true;
                break;
            }
        }
        if !trimmed {
            break;
        }
    }
    truncated
}

pub(crate) fn finish(value: &mut Value, keys: &[&str]) {
    let truncated = enforce_cap(value, keys);
    let current = value
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    value["truncated"] = json!(current || truncated);
}

fn array_len(value: &Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|array| array.len())
        .unwrap_or(0)
}

fn json_len(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fixture, version_fixture};

    #[test]
    fn sections_split_on_headings() {
        let (_dir, index) = fixture();
        let page = index
            .docs
            .iter()
            .find(|page| page.slug == "guides/routing")
            .expect("routing page");
        let headings: Vec<&str> = page
            .sections
            .iter()
            .map(|section| section.heading.as_str())
            .collect();
        assert_eq!(
            headings,
            ["Routing", "Direct handlers", "Nested details", "RouteSpec"]
        );
        assert_eq!(page.sections[1].anchor, "direct-handlers");
        assert_eq!(page.sections[1].level, 2);
        assert!(page.sections[1].start_line < page.sections[2].start_line);
        assert_eq!(page.sections[1].end_line + 1, page.sections[2].start_line);
    }

    #[test]
    fn docs_only_index_skips_sources_but_keeps_search() {
        let (dir, _) = fixture();
        let index = DocsIndex::build_docs_only(dir.path(), "0.1.0", "sha").expect("docs index");
        assert!(!index.docs.is_empty());
        assert!(index.sources.is_empty());
        assert!(index.crates.is_empty());
        assert!(!index.search_docs("RouteSpec", 10).is_empty());
    }

    #[test]
    fn index_config_customizes_the_source_allowlist() {
        let (dir, _) = fixture();
        let config = IndexConfig::default().source_allowlist(["crates"]);
        let index =
            DocsIndex::build_with_config(dir.path(), "0.1.0", "sha", &config).expect("index");
        assert!(!index.docs.is_empty());
        assert!(!index.sources.is_empty());
        assert!(
            index
                .sources
                .iter()
                .all(|source| source.path.starts_with("crates/")),
            "only the configured allowlist is read: {:?}",
            index
                .sources
                .iter()
                .map(|source| &source.path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn frontmatter_is_indexed_leniently() {
        let (_dir, index) = fixture();
        let page = index
            .docs
            .iter()
            .find(|page| page.slug == "guides/routing")
            .expect("routing page");
        assert_eq!(page.frontmatter.tags, ["routing", "handlers"]);
        assert_eq!(page.frontmatter.crate_name.as_deref(), Some("rume-http"));
        assert_eq!(page.title, "Routing");
    }

    #[test]
    fn search_ranks_heading_matches_first() {
        let (_dir, index) = fixture();
        let hits = index.search_docs("RouteSpec", 10);
        assert!(!hits.is_empty());
        assert_eq!(hits[0]["heading"], "RouteSpec");
        assert_eq!(hits[0]["path"], "docs/guides/routing.md");
        assert_eq!(hits[0]["location"], "docs/guides/routing.md#routespec");
        let scores: Vec<i64> = hits
            .iter()
            .map(|hit| hit["score"].as_i64().expect("score"))
            .collect();
        assert!(scores.windows(2).all(|pair| pair[0] >= pair[1]));

        // Deterministic: the same query yields the same order.
        let again = index.search_docs("RouteSpec", 10);
        assert_eq!(hits, again);
    }

    #[test]
    fn read_doc_scopes_to_heading_subtree() {
        let (_dir, index) = fixture();
        let scoped = index
            .read_doc("docs/guides/routing.md", Some("Direct handlers"), 1)
            .expect("heading read");
        let content = scoped["content"].as_str().expect("content");
        assert!(content.starts_with("## Direct handlers"));
        assert!(content.contains("Nested handler details"));
        assert!(!content.contains("RouteSpec records"));
        assert_eq!(scoped["heading"], "Direct handlers");

        let whole = index
            .read_doc("guides/routing", None, 1)
            .expect("whole page");
        let content = whole["content"].as_str().expect("content");
        assert!(content.contains("Intro to routing."));
        assert!(!content.contains("title: Routing"));

        let missing = index.read_doc("guides/routing", Some("Nope"), 1);
        assert!(matches!(missing, Err(DocsError::NotFound(_))));
    }

    #[test]
    fn read_doc_paginates_large_pages() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let mut markdown = String::from("---\ntitle: Huge\n---\n\n# Huge\n\n## Big section\n\n");
        for number in 0..4000 {
            markdown.push_str(&format!("line {number} with some repeated padding text\n"));
        }
        std::fs::create_dir_all(root.join("docs")).expect("docs dir");
        std::fs::write(root.join("docs/huge.md"), markdown).expect("write page");
        let index = DocsIndex::build(root, "0.1.0", "sha").expect("index");
        let first = index.read_doc("huge", None, 1).expect("page 1");
        assert_eq!(first["truncated"], true);
        assert!(first["pages"].as_u64().expect("pages") > 1);
        assert_eq!(first["page"], 1);
        assert_eq!(first["next_page"], 2);
        let second = index.read_doc("huge", None, 2).expect("page 2");
        assert_ne!(first["content"], second["content"]);
        let out_of_range = index.read_doc("huge", None, 9999);
        assert!(matches!(out_of_range, Err(DocsError::InvalidParams(_))));
    }

    #[test]
    fn read_source_numbers_lines_and_bounds_ranges() {
        let (_dir, index) = fixture();
        let file = index
            .read_source("crates/alpha/src/lib.rs", Some(2), Some(4))
            .expect("source read");
        let content = file["content"].as_str().expect("content");
        assert!(content.starts_with("2: "));
        assert!(content.contains("3: "));
        assert_eq!(file["path"], "crates/alpha/src/lib.rs");
        assert_eq!(file["truncated"], false);

        let default_range = index
            .read_source("crates/alpha/src/lib.rs", None, None)
            .expect("default read");
        assert_eq!(default_range["start"], 1);
    }

    #[test]
    fn read_source_truncates_large_ranges() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("crates/big/src")).expect("dirs");
        let mut source = String::new();
        for number in 0..2000 {
            source.push_str(&format!(
                "pub const LINE_{number}: &str = \"{pad}\";\n",
                pad = "x".repeat(80)
            ));
        }
        std::fs::write(root.join("crates/big/src/lib.rs"), source).expect("write source");
        let index = DocsIndex::build(root, "0.1.0", "sha").expect("index");
        let read = index
            .read_source("crates/big/src/lib.rs", None, None)
            .expect("bounded read");
        assert_eq!(read["truncated"], true);
        assert!(read["content"].as_str().expect("content").len() <= MAX_CONTENT_BYTES);
        assert!(read["next_start"].as_u64().expect("next_start") > 1);
    }

    #[test]
    fn lists_and_greps_are_filterable() {
        let (_dir, index) = fixture();
        let docs = index.list_docs(Some("guides")).expect("list docs");
        assert_eq!(docs["total"], 1);
        assert_eq!(docs["docs"][0]["slug"], "guides/routing");

        let sources = index
            .list_source(Some("crates/alpha"))
            .expect("list source");
        assert_eq!(sources["total"], 2);
        assert_eq!(sources["files"][0]["path"], "crates/alpha/Cargo.toml");
        assert_eq!(sources["files"][1]["path"], "crates/alpha/src/lib.rs");
        assert_eq!(sources["files"][1]["crate"], "rume-alpha");

        let grep = index.grep_docs("RouteSpec", &[], 1).expect("grep docs");
        assert_eq!(grep["returned"], 2);
        assert_eq!(grep["matches"][0]["heading"], "RouteSpec");
        assert!(
            !grep["matches"][0]["before"]
                .as_array()
                .expect("before")
                .is_empty()
        );

        let source_grep = index
            .grep_source("alpha_handler", &[], 0)
            .expect("grep source");
        assert_eq!(source_grep["returned"], 1);
        assert_eq!(source_grep["matches"][0]["path"], "crates/alpha/src/lib.rs");
    }

    #[test]
    fn source_allowlist_rejects_denied_paths() {
        let (_dir, index) = fixture();
        for path in [
            "AGENTS.md",
            ".env",
            "target/secret.rs",
            "plans/secret.md",
            "prompts/secret.md",
            ".agents/skill.md",
            "crates/alpha/.env",
            "crates/../AGENTS.md",
            "crates\\..\\AGENTS.md",
        ] {
            let result = index.read_source(path, None, None);
            assert!(
                matches!(result, Err(DocsError::PathNotAllowed(_))),
                "{path} must be rejected, got {result:?}"
            );
        }
        for source in &index.sources {
            assert!(
                !source.path.contains("AGENTS.md")
                    && !source.path.contains(".env")
                    && !source.path.starts_with("target/")
                    && !source.path.starts_with("plans/")
                    && !source.path.starts_with("prompts/")
                    && !source.path.starts_with(".agents/"),
                "denied file indexed: {}",
                source.path
            );
        }
    }

    #[test]
    fn absolute_paths_outside_root_are_rejected() {
        let (_dir, index) = fixture();
        let result = index.read_source("/etc/passwd", None, None);
        assert!(matches!(result, Err(DocsError::PathNotAllowed(_))));
    }

    #[test]
    fn crate_map_lists_workspace_dag() {
        let (_dir, index) = fixture();
        let map = index.crate_map();
        assert_eq!(map["count"], 1);
        assert_eq!(map["crates"][0]["name"], "rume-alpha");
        assert_eq!(map["crates"][0]["path"], "crates/alpha");
        assert_eq!(
            map["crates"][0]["description"],
            "Alpha crate for docs tests."
        );
    }

    #[test]
    fn explain_error_searches_docs_and_source() {
        let (_dir, index) = fixture();
        let explanation = index
            .explain_error("error[E0277]: the trait bound `X: Y` is not satisfied")
            .expect("explain");
        assert_eq!(explanation["error_code"], "E0277");
        assert!(!explanation["hints"].as_array().expect("hints").is_empty());
    }

    #[test]
    fn from_versions_rejects_duplicate_labels_and_unknown_defaults() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let duplicate = DocsIndex::from_versions(
            vec![
                VersionSource::new("0.1", root),
                VersionSource::new("0.1", root),
            ],
            "0.1",
        );
        assert!(matches!(duplicate, Err(DocsError::InvalidParams(_))));

        let unknown = DocsIndex::from_versions(vec![VersionSource::new("0.1", root)], "9.9");
        assert!(matches!(unknown, Err(DocsError::VersionUnavailable { .. })));

        let empty = DocsIndex::from_versions(Vec::new(), "0.1");
        assert!(matches!(empty, Err(DocsError::InvalidParams(_))));
    }

    #[test]
    fn versions_index_distinct_docs_and_sources() {
        let (_dir, index) = version_fixture();
        assert_eq!(index.default_version(), "0.2");
        assert_eq!(index.available_versions(), ["0.1", "0.2"]);

        let old = index.resolve(Some("0.1")).expect("0.1 index");
        let new = index.resolve(Some("0.2")).expect("0.2 index");
        let old_docs = old.docs[0].lines.join("\n");
        let new_docs = new.docs[0].lines.join("\n");
        assert!(old_docs.contains("in 0.1"));
        assert!(!old_docs.contains("in 0.2"));
        assert!(new_docs.contains("in 0.2"));
        assert!(!new_docs.contains("in 0.1"));

        assert!(
            old.sources
                .iter()
                .any(|file| file.path == "crates/alpha/src/lib.rs")
        );
        assert!(
            !old.sources
                .iter()
                .any(|file| file.path.starts_with("crates/beta"))
        );
        assert!(
            new.sources
                .iter()
                .any(|file| file.path == "crates/beta/src/lib.rs")
        );
        assert!(
            !new.sources
                .iter()
                .any(|file| file.path.starts_with("crates/alpha"))
        );
    }

    #[test]
    fn search_and_read_resolve_the_requested_version() {
        let (_dir, index) = version_fixture();

        let old = index.resolve(Some("0.1")).expect("0.1 index");
        let old_hits = old.search_docs("RouteSpec", 10);
        assert!(!old_hits.is_empty());
        assert!(old_hits[0]["snippet"].as_str().unwrap().contains("0.1"));
        let old_read = old.read_doc("guides/routing", None, 1).expect("0.1 read");
        assert_eq!(old_read["version"], "0.1");
        assert_eq!(old_read["sha"], "test-sha");
        assert!(old_read["content"].as_str().unwrap().contains("in 0.1"));

        let new = index.resolve(Some("0.2")).expect("0.2 index");
        let new_hits = new.search_docs("RouteSpec", 10);
        assert!(!new_hits.is_empty());
        assert!(new_hits[0]["snippet"].as_str().unwrap().contains("0.2"));
        let new_read = new.read_doc("guides/routing", None, 1).expect("0.2 read");
        assert_eq!(new_read["version"], "0.2");
        assert!(new_read["content"].as_str().unwrap().contains("in 0.2"));
    }

    #[test]
    fn omitted_version_uses_the_default() {
        let (_dir, index) = version_fixture();
        let default = index.resolve(None).expect("default index");
        assert_eq!(default.version, "0.2");
        assert_eq!(default.sha, "test-sha");
        let read = default.read_doc("guides/routing", None, 1).expect("read");
        assert!(read["content"].as_str().unwrap().contains("in 0.2"));
    }

    #[test]
    fn unknown_version_lists_every_available_version() {
        let (_dir, index) = version_fixture();
        let error = index.resolve(Some("9.9")).expect_err("unknown version");
        match error {
            DocsError::VersionUnavailable {
                requested,
                available,
            } => {
                assert_eq!(requested, "9.9");
                assert_eq!(available, ["0.1", "0.2"]);
            }
            other => panic!("expected VersionUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn grep_and_crate_map_are_version_scoped() {
        let (_dir, index) = version_fixture();
        let old = index.resolve(Some("0.1")).expect("0.1 index");
        let new = index.resolve(Some("0.2")).expect("0.2 index");

        let old_grep = old.grep_source("alpha_handler", &[], 0).expect("old grep");
        assert_eq!(old_grep["returned"], 1);
        assert_eq!(old_grep["matches"][0]["path"], "crates/alpha/src/lib.rs");
        let new_grep = new.grep_source("alpha_handler", &[], 0).expect("new grep");
        assert_eq!(new_grep["returned"], 0);

        let old_map = old.crate_map();
        assert_eq!(old_map["crates"][0]["name"], "rume-alpha");
        let new_map = new.crate_map();
        assert_eq!(new_map["crates"][0]["name"], "rume-beta");
    }

    #[test]
    fn allowlist_and_paths_are_enforced_per_version_root() {
        let (_dir, index) = version_fixture();
        let old = index.resolve(Some("0.1")).expect("0.1 index");
        let new = index.resolve(Some("0.2")).expect("0.2 index");

        for (version, path) in [
            (old, "AGENTS.md"),
            (old, ".env"),
            (old, "plans/secret.md"),
            (new, "AGENTS.md"),
            (new, ".env"),
            (new, "target/secret.rs"),
        ] {
            let result = version.read_source(path, None, None);
            assert!(
                matches!(result, Err(DocsError::PathNotAllowed(_))),
                "{path} must be rejected in {}",
                version.version
            );
        }

        // A file that exists in 0.1 is not visible through 0.2.
        let cross = new.read_source("crates/alpha/src/lib.rs", None, None);
        assert!(matches!(cross, Err(DocsError::NotFound(_))));

        // An absolute path into 0.1 cannot escape into the 0.2 root.
        let old_file = old.root.join("crates/alpha/src/lib.rs");
        let escape = new.read_source(old_file.to_str().expect("path"), None, None);
        assert!(matches!(escape, Err(DocsError::PathNotAllowed(_))));
    }

    #[test]
    fn truncation_applies_within_a_version() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let old = root.join("0.1");
        std::fs::create_dir_all(old.join("crates/big/src")).expect("dirs");
        let mut source = String::new();
        for number in 0..2000 {
            source.push_str(&format!(
                "pub const LINE_{number}: &str = \"{pad}\";\n",
                pad = "x".repeat(80)
            ));
        }
        std::fs::write(old.join("crates/big/src/lib.rs"), source).expect("write source");
        let new = root.join("0.2");
        std::fs::create_dir_all(new.join("docs")).expect("dirs");
        std::fs::write(new.join("docs/index.md"), "# Small\n").expect("write docs");

        let index = DocsIndex::from_versions(
            vec![
                VersionSource::new("0.1", old),
                VersionSource::new("0.2", new),
            ],
            "0.2",
        )
        .expect("versioned index");

        let read = index
            .resolve(Some("0.1"))
            .expect("0.1 index")
            .read_source("crates/big/src/lib.rs", None, None)
            .expect("bounded read");
        assert_eq!(read["truncated"], true);
        assert!(read["content"].as_str().expect("content").len() <= MAX_CONTENT_BYTES);
        assert!(read["next_start"].as_u64().expect("next_start") > 1);

        // The same path is absent from the other version.
        let other = index.resolve(Some("0.2")).expect("0.2 index").read_source(
            "crates/big/src/lib.rs",
            None,
            None,
        );
        assert!(matches!(other, Err(DocsError::NotFound(_))));
    }
}
