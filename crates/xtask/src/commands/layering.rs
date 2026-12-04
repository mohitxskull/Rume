//! Enforces the one-way dependency rule between the framework and extensions.
//!
//! `extensions/*` may depend on `crates/*`; `crates/*` must never depend on an
//! extension. This keeps the framework small and prevents extension needs from
//! shaping core APIs.

use std::fs;
use std::path::Path;

use crate::util::workspace_root;

/// Verifies that no crate under `crates/` depends on a package under `extensions/`.
pub fn run_layering() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace_root()?;
    let extensions = package_names(&root.join("extensions"))?;

    let mut violations = Vec::new();
    for (directory, package) in package_names_with_dirs(&root.join("crates"))? {
        let manifest = fs::read_to_string(directory.join("Cargo.toml"))?;
        for extension in &extensions {
            if depends_on(&manifest, extension) {
                violations.push(format!("{package} depends on extension {extension}"));
            }
        }
    }

    if violations.is_empty() {
        println!(
            "layering ok: crates/* does not depend on extensions/* ({} extensions checked)",
            extensions.len()
        );
        Ok(())
    } else {
        for violation in &violations {
            eprintln!("layering violation: {violation}");
        }
        Err("core crates must not depend on extensions".into())
    }
}

fn package_names(root: &Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(package_names_with_dirs(root)?
        .into_iter()
        .map(|(_, name)| name)
        .collect())
}

fn package_names_with_dirs(
    root: &Path,
) -> Result<Vec<(std::path::PathBuf, String)>, Box<dyn std::error::Error>> {
    let mut packages = Vec::new();
    if !root.exists() {
        return Ok(packages);
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let manifest = entry.path().join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = fs::read_to_string(&manifest)?;
        if let Some(name) = package_name(&text) {
            packages.push((entry.path(), name));
        }
    }
    packages.sort();
    Ok(packages)
}

fn package_name(manifest: &str) -> Option<String> {
    manifest.lines().find_map(|line| {
        let value = line.trim().strip_prefix("name")?.trim_start();
        let value = value.strip_prefix('=')?.trim();
        Some(value.trim_matches('"').to_string())
    })
}

fn depends_on(manifest: &str, package: &str) -> bool {
    manifest.lines().any(|line| {
        let line = line.trim();
        line.strip_prefix(package).is_some_and(|rest| {
            rest.starts_with('.') || rest.starts_with('=') || rest.starts_with(char::is_whitespace)
        }) || line == format!("[{package}]")
    })
}
