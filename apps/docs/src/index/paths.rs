use std::fs;
use std::path::{Component, Path};

use crate::error::DocsError;

use super::{CrateNode, MAX_SOURCE_FILE_BYTES, SOURCE_ALLOWLIST};

pub(super) const DENIED_NAMES: &[&str] = &[
    ".git",
    "target",
    "plans",
    "prompts",
    ".agents",
    "node_modules",
    "AGENTS.md",
];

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

pub(super) fn normalize_input_path(raw: &str, root: &Path) -> Result<String, DocsError> {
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

pub(super) fn normalize_doc_prefix(raw: &str, root: &Path) -> Result<String, DocsError> {
    let normalized = normalize_input_path(raw, root)?;
    reject_denied(&normalized)?;
    Ok(doc_slug(&normalized))
}

pub(super) fn reject_denied(path: &str) -> Result<(), DocsError> {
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

pub(super) fn path_allowlisted(path: &str) -> bool {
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

pub(super) fn read_text_file(path: &Path) -> Option<String> {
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

pub(super) fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(super) fn crate_for_path(path: &str, crates: &[CrateNode]) -> Option<String> {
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
