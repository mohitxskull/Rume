//! Validation and normalization of mount paths for optional surfaces.

use std::fmt;

/// Normalizes a mount path such as the ops, dev-dashboard or metrics base path.
///
/// Accepts a leading `/`, rejects empty or dot segments, path parameters,
/// wildcards, control characters and whitespace, strips one trailing slash, and
/// returns the canonical form. This is the single validator used by every
/// surface so an invalid path fails with a typed error instead of panicking
/// inside Axum.
pub fn normalize_mount_path(path: &str) -> Result<String, MountPathError> {
    let path = path.trim();
    if !path.starts_with('/') {
        return Err(MountPathError::new(path, "must start with '/'"));
    }
    if path.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(MountPathError::new(
            path,
            "must not contain whitespace or control characters",
        ));
    }
    if path.chars().any(|c| matches!(c, ':' | '{' | '}' | '*')) {
        return Err(MountPathError::new(
            path,
            "must not contain path parameters or wildcards",
        ));
    }

    let mut segments: Vec<&str> = path.split('/').skip(1).collect();
    // One trailing slash is harmless and normalized away.
    if segments.last() == Some(&"") {
        segments.pop();
    }
    if segments.is_empty() {
        return Err(MountPathError::new(path, "must not be the root path"));
    }
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err(MountPathError::new(
            path,
            "must not contain empty, '.' or '..' segments",
        ));
    }

    Ok(format!("/{}", segments.join("/")))
}

/// A mount path that cannot be used as an Axum route prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountPathError {
    path: String,
    reason: &'static str,
}

impl MountPathError {
    fn new(path: &str, reason: &'static str) -> Self {
        Self {
            path: path.to_string(),
            reason,
        }
    }

    /// The rejected path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Why it was rejected.
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for MountPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid mount path {:?}: {}", self.path, self.reason)
    }
}

impl std::error::Error for MountPathError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_and_normalizes_real_mount_paths() {
        for (input, expected) in [
            ("/ops", "/ops"),
            ("/ops/", "/ops"),
            ("/_rume/dev", "/_rume/dev"),
            ("  /metrics  ", "/metrics"),
        ] {
            assert_eq!(normalize_mount_path(input).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_paths_that_would_panic_in_axum() {
        for input in [
            "",
            "//",
            "/",
            "ops",
            "//ops",
            "/ops//dev",
            "/ops/../x",
            "/o ps",
            "/ops/{id}",
            "/ops/*rest",
            "/ops:dev",
        ] {
            assert!(
                normalize_mount_path(input).is_err(),
                "{input:?} must be rejected"
            );
        }
    }
}
