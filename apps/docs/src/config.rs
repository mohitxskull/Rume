//! Shared configuration for the docs site and the MCP transports.
//!
//! One [`DocsConfig`] feeds both `rume-docs` (site + HTTP MCP) and
//! `rume-docs mcp` (stdio), so the transports always agree on the indexed tree.

use std::path::PathBuf;

use crate::docs_mcp::{DocsError, DocsIndex, IndexConfig, McpOptions, VersionSource};
use crate::site::DEFAULT_DOCS_VERSION;

/// Configuration shared by the HTTP docs site and the stdio MCP.
#[derive(Debug, Clone)]
pub struct DocsConfig {
    /// Repository root to index.
    pub root: PathBuf,
    /// Version label for the default index.
    pub version: String,
    /// Source identifier echoed in MCP responses.
    pub sha: String,
    /// Raw `RUME_DOCS_VERSIONS` value (`label` or `label=path` entries).
    pub versions_env: Option<String>,
    /// Public origin used by `sitemap.xml` and `robots.txt`.
    pub base_url: Option<String>,
    /// HTTP bind address.
    pub addr: String,
    /// Index options: docs-only for the site, sources for the MCP by default.
    pub index: IndexConfig,
}

impl DocsConfig {
    /// Reads the shared environment configuration.
    pub fn from_env() -> Self {
        Self {
            root: std::env::var_os("DOCS_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(find_docs_root),
            version: std::env::var("RUME_DOCS_VERSION")
                .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
            sha: std::env::var("RUME_DOCS_SHA").unwrap_or_else(|_| "unknown".to_string()),
            versions_env: std::env::var("RUME_DOCS_VERSIONS").ok(),
            base_url: std::env::var("RUME_DOCS_BASE_URL").ok(),
            addr: std::env::var("DOCS_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".to_string()),
            index: IndexConfig::docs_only(),
        }
    }

    /// Applies `rume-docs mcp` flags over the environment.
    pub fn apply_mcp_options(&mut self, options: &McpOptions) {
        if let Some(source) = &options.source {
            self.root = source.clone();
        }
        if let Some(version) = &options.version {
            self.version = version.clone();
        }
        if let Some(sha) = &options.sha {
            self.sha = sha.clone();
        }
        if options.no_source {
            self.index = IndexConfig::docs_only();
        }
        if !options.allow_sources.is_empty() {
            self.index = self
                .index
                .clone()
                .source_allowlist(options.allow_sources.clone());
        }
    }

    /// Version entries as `(label, checkout root)`, deduplicated and validated.
    pub fn version_entries(&self) -> Vec<(String, PathBuf)> {
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in self.versions_env.as_deref().unwrap_or_default().split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (label, root) = match entry.split_once('=') {
                Some((label, path)) => (label.trim(), Some(path.trim())),
                None => (entry, None),
            };
            if !valid_version(label) || entries.iter().any(|(seen, _)| seen == label) {
                continue;
            }
            let root = match root {
                Some(path) if !path.is_empty() => PathBuf::from(path),
                Some(_) => continue,
                None => self.root.clone(),
            };
            entries.push((label.to_string(), root));
        }
        if entries.is_empty() {
            entries.push((DEFAULT_DOCS_VERSION.to_string(), self.root.clone()));
        }
        entries
    }

    /// Labels served by versioned routing, in declaration order.
    pub fn version_labels(&self) -> Vec<String> {
        self.version_entries()
            .into_iter()
            .map(|(label, _)| label)
            .collect()
    }

    /// Builds the index once for whichever transport will use it.
    ///
    /// Multi-version `label=path` entries are honored when source indexing is
    /// enabled; otherwise the single root is indexed.
    pub fn build_index(&self) -> Result<DocsIndex, DocsError> {
        let entries = self.version_entries();
        let multi = entries.len() > 1 || entries.iter().any(|(_, root)| root != &self.root);
        if self.index.includes_sources() && multi {
            let default = if entries.iter().any(|(label, _)| label == &self.version) {
                self.version.clone()
            } else {
                entries[0].0.clone()
            };
            let sources = entries
                .into_iter()
                .map(|(label, root)| VersionSource::new(label, root));
            let mut index = DocsIndex::from_versions_with_config(sources, default, &self.index)?;
            index.set_sha(self.sha.clone());
            Ok(index)
        } else {
            DocsIndex::build_with_config(
                &self.root,
                self.version.clone(),
                self.sha.clone(),
                &self.index,
            )
        }
    }
}

/// Returns whether `value` is safe to use as a version path segment.
pub fn valid_version(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value != "latest"
        && !value.contains(['/', '\\', ',', '='])
        && !value.chars().any(char::is_control)
        && !value.chars().any(char::is_whitespace)
}

/// Finds the repository root by walking up until `docs/index.md` exists.
pub fn find_docs_root() -> PathBuf {
    let mut directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    loop {
        if directory.join("docs").join("index.md").is_file() {
            return directory;
        }
        if !directory.pop() {
            return PathBuf::from(".");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{DEFAULT_DOCS_VERSION, DocsConfig, IndexConfig};

    fn config(versions: Option<&str>) -> DocsConfig {
        DocsConfig {
            root: PathBuf::from("/repo"),
            version: "0.1.0".to_string(),
            sha: "sha".to_string(),
            versions_env: versions.map(str::to_string),
            base_url: None,
            addr: "127.0.0.1:0".to_string(),
            index: IndexConfig::docs_only(),
        }
    }

    #[test]
    fn version_entries_keep_order_and_split_paths() {
        let entries = config(Some("0.2=/srv/rume-0.2, 0.1=/srv/rume-0.1")).version_entries();
        assert_eq!(
            entries[0],
            ("0.2".to_string(), PathBuf::from("/srv/rume-0.2"))
        );
        assert_eq!(
            entries[1],
            ("0.1".to_string(), PathBuf::from("/srv/rume-0.1"))
        );
    }

    #[test]
    fn plain_labels_share_the_root() {
        let entries = config(Some("main, next")).version_entries();
        assert_eq!(entries[0], ("main".to_string(), PathBuf::from("/repo")));
        assert_eq!(entries[1], ("next".to_string(), PathBuf::from("/repo")));
    }

    #[test]
    fn keeps_equals_signs_inside_paths() {
        let entries = config(Some("0.1=/tmp/rume=a")).version_entries();
        assert_eq!(entries[0].1, PathBuf::from("/tmp/rume=a"));
    }

    #[test]
    fn skips_unsafe_empty_and_duplicate_entries() {
        let entries =
            config(Some("../etc, latest, 0.1, 0.1=/other, 0. 2=x, =x, 0.3=")).version_entries();
        assert_eq!(entries, vec![("0.1".to_string(), PathBuf::from("/repo"))]);
    }

    #[test]
    fn falls_back_to_the_default_version() {
        let entries = config(None).version_entries();
        assert_eq!(
            entries,
            vec![(DEFAULT_DOCS_VERSION.to_string(), PathBuf::from("/repo"))]
        );
    }
}
