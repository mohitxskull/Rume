//! The in-memory docs/source index and its deterministic search.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::DocsError;
pub use crate::frontmatter::Frontmatter;

mod loading;
mod paths;
mod query;
mod response;
mod search;
#[cfg(test)]
mod tests;
mod text;

pub use self::paths::{doc_slug, slugify};
pub(crate) use self::response::finish;

use self::text::lines_range;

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
