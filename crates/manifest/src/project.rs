//! Project identity for a manifest.

use serde::{Deserialize, Serialize};

fn default_root() -> String {
    ".".to_string()
}

/// Identity of the project the manifest describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    /// Project name (usually the root directory name or Cargo package name).
    pub name: String,
    /// Project root, relative to the invocation directory when possible.
    #[serde(default = "default_root")]
    pub root: String,
    /// Primary SQL dialect, when known (canonical names: `postgres`, `mysql`, `sqlite`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<String>,
}

impl ProjectInfo {
    /// Creates project metadata with the default root (`.`) and no dialect.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            root: default_root(),
            dialect: None,
        }
    }

    /// Sets the project root path.
    pub fn with_root(mut self, root: impl Into<String>) -> Self {
        self.root = root.into();
        self
    }

    /// Sets the primary SQL dialect.
    pub fn with_dialect(mut self, dialect: impl Into<String>) -> Self {
        self.dialect = Some(dialect.into());
        self
    }
}

impl Default for ProjectInfo {
    fn default() -> Self {
        Self::new("rume-app")
    }
}
