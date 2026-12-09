//! `rume ai:rules`, `rume ai:context`, and `rume ai:prompt`.
//!
//! Rules and context are rendered from the project manifest loaded through the
//! same inspect machinery as `rume mcp`. Prompts additionally read
//! documentation from `docs/`: explicit `--include` paths are validated to stay
//! inside that tree, and without `--include` the request keywords select at
//! most three pages.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use rume_ai::{RuleFormat, context_json, rank_docs, render_context, render_prompt, render_rules};
use walkdir::WalkDir;

use crate::cli::AiFormat;

use super::inspect;

/// Maximum bytes read from one documentation page.
const MAX_DOC_BYTES: usize = 32 * 1024;

/// Renders rule files from the project manifest.
pub fn run_rules(format: AiFormat, out: Option<PathBuf>, bin: Option<&str>) {
    let manifest = inspect::load_manifest(bin);
    let rendered: Vec<(RuleFormat, String)> = selected_formats(format)
        .into_iter()
        .map(|format| (format, render_rules(&manifest, format)))
        .collect();

    match out {
        Some(dir) => match write_rules(&dir, &rendered) {
            Ok(()) => {
                for (format, _) in &rendered {
                    println!("wrote {}", dir.join(format.file_name()).display());
                }
            }
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        },
        None => print_rules(&rendered),
    }
}

/// Prints compact project context (or its JSON slice).
pub fn run_context(json: bool, bin: Option<&str>) {
    let manifest = inspect::load_manifest(bin);
    if json {
        match serde_json::to_string_pretty(&context_json(&manifest)) {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => {
                eprintln!("error: failed to render context JSON: {err}");
                std::process::exit(1);
            }
        }
    } else {
        print!("{}", render_context(&manifest));
    }
}

/// Assembles a prompt from the request, context, conventions, and docs.
pub fn run_prompt(request: &str, format: AiFormat, include: &[PathBuf], bin: Option<&str>) {
    let request = request.trim();
    if request.is_empty() {
        eprintln!("error: the prompt request must not be empty");
        std::process::exit(2);
    }
    let Some(format) = rule_format(format) else {
        eprintln!("error: --format all is only supported by ai:rules");
        std::process::exit(2);
    };

    let manifest = inspect::load_manifest(bin);
    let docs_root = PathBuf::from("docs");
    let docs = if include.is_empty() {
        auto_docs(&docs_root, request)
    } else {
        match include_docs(&docs_root, include) {
            Ok(docs) => docs,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        }
    };

    print!("{}", render_prompt(&manifest, request, format, &docs));
}

/// Converts the CLI enum into a renderable format (`All` has no single format).
fn rule_format(format: AiFormat) -> Option<RuleFormat> {
    match format {
        AiFormat::Agents => Some(RuleFormat::Agents),
        AiFormat::Claude => Some(RuleFormat::Claude),
        AiFormat::Cursor => Some(RuleFormat::Cursor),
        AiFormat::Copilot => Some(RuleFormat::Copilot),
        AiFormat::All => None,
    }
}

fn selected_formats(format: AiFormat) -> Vec<RuleFormat> {
    match rule_format(format) {
        Some(format) => vec![format],
        None => RuleFormat::ALL.to_vec(),
    }
}

fn print_rules(rendered: &[(RuleFormat, String)]) {
    let multiple = rendered.len() > 1;
    for (index, (format, content)) in rendered.iter().enumerate() {
        if multiple {
            println!("===== {} =====", format.file_name());
            println!();
        }
        println!("{}", content.trim_end());
        if multiple && index + 1 < rendered.len() {
            println!();
        }
    }
}

/// Writes one file per format under `out`, creating the directory if needed.
fn write_rules(out: &Path, rendered: &[(RuleFormat, String)]) -> Result<(), String> {
    if out.exists() && !out.is_dir() {
        return Err(format!("--out '{}' is not a directory", out.display()));
    }
    std::fs::create_dir_all(out)
        .map_err(|err| format!("failed to create '{}': {err}", out.display()))?;
    for (format, content) in rendered {
        let path = out.join(format.file_name());
        std::fs::write(&path, content)
            .map_err(|err| format!("failed to write '{}': {err}", path.display()))?;
    }
    Ok(())
}

fn include_docs(docs_root: &Path, include: &[PathBuf]) -> Result<Vec<(String, String)>, String> {
    let mut docs = Vec::new();
    for raw in include {
        let (path, label) = resolve_include(docs_root, raw)?;
        let content = read_bounded(&path, MAX_DOC_BYTES)?;
        docs.push((label, content));
    }
    Ok(docs)
}

/// Resolves an `--include` path to a file under `docs_root`.
///
/// Accepts both `docs/guides/x.md` and `guides/x.md`. Absolute paths, `..`
/// components, symlinks escaping the docs tree, non-Markdown files, and paths
/// that do not resolve inside `docs/` are rejected.
fn resolve_include(docs_root: &Path, raw: &Path) -> Result<(PathBuf, String), String> {
    if raw.as_os_str().is_empty() {
        return Err("--include path must not be empty".to_string());
    }
    if raw.is_absolute() {
        return Err(format!(
            "--include '{}' must be relative to docs/",
            raw.display()
        ));
    }

    let mut relative = raw;
    if let Ok(stripped) = relative.strip_prefix("docs") {
        relative = stripped;
    }
    if relative.as_os_str().is_empty() {
        return Err(format!("--include '{}' is not a file", raw.display()));
    }
    for component in relative.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(format!(
                    "--include '{}' must stay inside docs/",
                    raw.display()
                ));
            }
        }
    }

    let root = docs_root
        .canonicalize()
        .map_err(|err| format!("docs directory is unavailable: {err}"))?;
    let resolved = root
        .join(relative)
        .canonicalize()
        .map_err(|err| format!("--include '{}' could not be read: {err}", raw.display()))?;
    if !resolved.starts_with(&root) {
        return Err(format!("--include '{}' escapes docs/", raw.display()));
    }
    if !resolved.is_file() {
        return Err(format!("--include '{}' is not a file", raw.display()));
    }
    if resolved.extension().and_then(|ext| ext.to_str()) != Some("md") {
        return Err(format!(
            "--include '{}' must be a Markdown file under docs/",
            raw.display()
        ));
    }

    let label = format!("docs/{}", relative.to_string_lossy().replace('\\', "/"));
    Ok((resolved, label))
}

/// Selects documentation pages by request keywords, bounded by
/// [`rume_ai::MAX_AUTO_DOCS`].
fn auto_docs(docs_root: &Path, request: &str) -> Vec<(String, String)> {
    if !docs_root.is_dir() {
        // Why: downstream projects do not ship the framework docs tree, but
        // the prompt should still select relevant framework guidance.
        return rank_embedded_docs(request);
    }

    let mut pages = Vec::new();
    for entry in WalkDir::new(docs_root)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        if let Ok(content) = read_bounded(path, MAX_DOC_BYTES) {
            let relative = path.strip_prefix(docs_root).unwrap_or(path);
            pages.push((
                format!("docs/{}", relative.to_string_lossy().replace('\\', "/")),
                content,
            ));
        }
    }

    rank_docs(request, &pages)
        .into_iter()
        .filter_map(|label| {
            pages
                .iter()
                .find(|(path, _)| path == &label)
                .map(|(path, content)| (path.clone(), content.clone()))
        })
        .collect()
}

/// Ranks the embedded docs catalog when no local `docs/` tree exists.
fn rank_embedded_docs(request: &str) -> Vec<(String, String)> {
    let pages = rume_ai::embedded_docs();
    rank_docs(request, &pages)
        .into_iter()
        .filter_map(|label| {
            pages
                .iter()
                .find(|(path, _)| path == &label)
                .map(|(path, content)| (path.clone(), content.clone()))
        })
        .collect()
}

/// Reads at most `limit` bytes, truncating on a character boundary.
fn read_bounded(path: &Path, limit: usize) -> Result<String, String> {
    let file = std::fs::File::open(path)
        .map_err(|err| format!("failed to open '{}': {err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read '{}': {err}", path.display()))?;

    let truncated = bytes.len() > limit;
    let mut end = bytes.len().min(limit);
    while end > 0 && std::str::from_utf8(&bytes[..end]).is_err() {
        end -= 1;
    }
    let mut text = String::from_utf8_lossy(&bytes[..end]).into_owned();
    if truncated {
        text.push_str("\n\n[truncated]");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use rume::manifest::{Manifest, ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry};
    use tempfile::tempdir;

    use super::*;

    fn manifest() -> Manifest {
        ManifestBuilder::new(ProjectInfo::new("demo"))
            .module(ModuleEntry::new("orders"))
            .route(RouteEntry::new("GET", "/orders").named("orders.index"))
            .build()
            .expect("valid manifest")
    }

    fn write_docs(root: &Path) {
        std::fs::create_dir_all(root.join("guides")).expect("docs dir");
        std::fs::write(root.join("guides/routing.md"), "# Routing\n\nAdd a route.").expect("doc");
        std::fs::write(root.join("guides/sql.md"), "# SQL\n\nBind parameters.").expect("doc");
        std::fs::write(root.join("guides/notes.txt"), "not markdown").expect("doc");
    }

    #[test]
    fn resolve_include_accepts_relative_and_docs_prefixed_paths() {
        let dir = tempdir().expect("tempdir");
        let docs = dir.path().join("docs");
        write_docs(&docs);

        let (path, label) =
            resolve_include(&docs, Path::new("guides/routing.md")).expect("relative path");
        assert_eq!(label, "docs/guides/routing.md");
        assert!(path.ends_with("docs/guides/routing.md"));

        let (_, label) =
            resolve_include(&docs, Path::new("docs/guides/routing.md")).expect("prefixed path");
        assert_eq!(label, "docs/guides/routing.md");
    }

    #[test]
    fn resolve_include_rejects_traversal_absolute_and_non_docs_paths() {
        let dir = tempdir().expect("tempdir");
        let docs = dir.path().join("docs");
        write_docs(&docs);
        std::fs::write(dir.path().join("outside.md"), "outside").expect("outside doc");

        for raw in [
            Path::new("../outside.md"),
            Path::new("docs/../outside.md"),
            Path::new("/etc/passwd"),
        ] {
            assert!(
                resolve_include(&docs, raw).is_err(),
                "{raw:?} must be rejected"
            );
        }

        assert!(
            resolve_include(&docs, Path::new("outside.md")).is_err(),
            "a path outside docs/ must be rejected"
        );
        assert!(
            resolve_include(&docs, Path::new("guides/notes.txt")).is_err(),
            "non-Markdown files must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_include_rejects_symlinks_escaping_docs() {
        let dir = tempdir().expect("tempdir");
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).expect("docs dir");
        std::fs::write(dir.path().join("outside.md"), "outside").expect("outside doc");
        std::os::unix::fs::symlink(dir.path().join("outside.md"), docs.join("link.md"))
            .expect("symlink");

        assert!(resolve_include(&docs, Path::new("link.md")).is_err());
    }

    #[test]
    fn write_rules_creates_every_format_and_is_idempotent() {
        let dir = tempdir().expect("tempdir");
        let out = dir.path().join("rules");
        let manifest = manifest();
        let rendered: Vec<(RuleFormat, String)> = RuleFormat::ALL
            .into_iter()
            .map(|format| (format, render_rules(&manifest, format)))
            .collect();

        write_rules(&out, &rendered).expect("first write");
        let first: Vec<String> = RuleFormat::ALL
            .into_iter()
            .map(|format| std::fs::read_to_string(out.join(format.file_name())).expect("file"))
            .collect();

        write_rules(&out, &rendered).expect("second write");
        let second: Vec<String> = RuleFormat::ALL
            .into_iter()
            .map(|format| std::fs::read_to_string(out.join(format.file_name())).expect("file"))
            .collect();

        assert_eq!(first, second);
        for format in RuleFormat::ALL {
            assert!(out.join(format.file_name()).is_file(), "{format:?}");
        }
    }

    #[test]
    fn write_rules_rejects_an_existing_file_as_out() {
        let dir = tempdir().expect("tempdir");
        let out = dir.path().join("rules");
        std::fs::write(&out, "not a directory").expect("file");
        let rendered = [(
            RuleFormat::Agents,
            render_rules(&manifest(), RuleFormat::Agents),
        )];
        assert!(write_rules(&out, &rendered).is_err());
    }

    #[test]
    fn auto_docs_selects_relevant_pages_only() {
        let dir = tempdir().expect("tempdir");
        let docs = dir.path().join("docs");
        write_docs(&docs);

        let selected = auto_docs(&docs, "add a route");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0, "docs/guides/routing.md");
        assert!(selected[0].1.contains("Add a route."));

        assert!(auto_docs(&docs, "quantum chromodynamics").is_empty());

        // Without a local docs tree the embedded catalog still answers.
        let embedded = auto_docs(&dir.path().join("missing"), "route");
        assert!(
            embedded
                .iter()
                .any(|(path, _)| path == "docs/guides/routing.md"),
            "embedded catalog should match `route`: {embedded:?}"
        );
        assert!(auto_docs(&dir.path().join("missing"), "quantum chromodynamics").is_empty());
    }

    #[test]
    fn read_bounded_truncates_on_a_char_boundary() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("doc.md");
        std::fs::write(&path, "abc€def").expect("doc");

        assert_eq!(read_bounded(&path, 64).expect("read"), "abc€def");
        let truncated = read_bounded(&path, 4).expect("read");
        assert!(truncated.starts_with("abc"));
        assert!(truncated.ends_with("[truncated]"));
        assert!(!truncated.contains('€'));
    }
}
