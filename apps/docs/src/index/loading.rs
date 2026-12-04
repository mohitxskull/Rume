use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use walkdir::{DirEntry, WalkDir};

use crate::error::DocsError;
use crate::frontmatter;

use super::paths::{
    DENIED_NAMES, crate_for_path, doc_slug, read_text_file, relative_path, slugify,
};
use super::{CrateNode, DocPage, DocSection, IndexConfig, SourceFile, VersionIndex};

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

impl VersionIndex {
    pub(super) fn build_inner(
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
}
