use serde_json::{Value, json};

use crate::error::DocsError;

use super::finish;
use super::paths::{
    doc_slug, normalize_doc_prefix, normalize_input_path, path_allowlisted, reject_denied, slugify,
};
use super::response::array_len;
use super::text::{lines_range, paginate, truncate_chars};
use super::{DocPage, DocSection, MAX_CONTENT_BYTES, SourceFile, VersionIndex};

impl VersionIndex {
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
