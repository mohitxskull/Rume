//! Project directory layout.

use std::path::{Path, PathBuf};

/// Project directory layout.
///
/// ```
/// use rume_foundation::paths::ProjectPaths;
///
/// let paths = ProjectPaths::from_root("/srv/app");
/// assert_eq!(
///     paths.config_path("app.toml"),
///     std::path::PathBuf::from("/srv/app/config/app.toml")
/// );
/// ```
#[derive(Debug, Clone)]
pub struct ProjectPaths {
    /// Project root directory.
    pub root: PathBuf,
    /// Configuration directory (`root/config`).
    pub config: PathBuf,
    /// Temporary directory (`root/tmp`).
    pub tmp: PathBuf,
    /// Public assets directory (`root/public`).
    pub public: PathBuf,
}

impl ProjectPaths {
    /// Derives the layout from a project root.
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            config: root.join("config"),
            tmp: root.join("tmp"),
            public: root.join("public"),
            root,
        }
    }

    /// Derives the layout from the current working directory.
    pub fn from_current_dir() -> Self {
        Self::from_root(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// Resolves a path inside the configuration directory.
    pub fn config_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.config.join(path.as_ref())
    }

    /// Resolves a path inside the temporary directory.
    pub fn tmp_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.tmp.join(path.as_ref())
    }

    /// Resolves a path inside the public assets directory.
    pub fn public_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.public.join(path.as_ref())
    }

    /// Resolves a path inside the migrations directory.
    pub fn migrations_path(&self, path: impl AsRef<Path>) -> PathBuf {
        self.root.join("migrations").join(path.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_derives_every_directory_from_the_root() {
        let paths = ProjectPaths::from_root("/srv/app");
        assert_eq!(paths.root, PathBuf::from("/srv/app"));
        assert_eq!(paths.config, PathBuf::from("/srv/app/config"));
        assert_eq!(paths.tmp, PathBuf::from("/srv/app/tmp"));
        assert_eq!(paths.public, PathBuf::from("/srv/app/public"));
    }

    #[test]
    fn accessors_join_relative_paths() {
        let paths = ProjectPaths::from_root("/srv/app");
        assert_eq!(
            paths.config_path("app.toml"),
            PathBuf::from("/srv/app/config/app.toml")
        );
        assert_eq!(
            paths.tmp_path("cache/x"),
            PathBuf::from("/srv/app/tmp/cache/x")
        );
        assert_eq!(
            paths.public_path("index.html"),
            PathBuf::from("/srv/app/public/index.html")
        );
        assert_eq!(
            paths.migrations_path("001.up.sql"),
            PathBuf::from("/srv/app/migrations/001.up.sql")
        );
    }

    #[test]
    fn from_current_dir_uses_the_working_directory() {
        let paths = ProjectPaths::from_current_dir();
        assert_eq!(paths.root, std::env::current_dir().unwrap());
    }
}
