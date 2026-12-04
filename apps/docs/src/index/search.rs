use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::{DocPage, DocSection, SourceFile, VersionIndex};

impl VersionIndex {
    /// Searches docs sections, ranking heading and title matches above body
    /// frequency. Ties break by path and line so results are deterministic.
    pub fn search_docs(&self, query: &str, limit: usize) -> Vec<Value> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let phrase = query.trim().to_lowercase();
        let mut hits: Vec<(i64, &DocPage, &DocSection)> = Vec::new();
        for page in &self.docs {
            for section in &page.sections {
                let score = score_doc(page, section, &terms, &phrase);
                if score > 0 {
                    hits.push((score, page, section));
                }
            }
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.path.cmp(&b.1.path))
                .then_with(|| a.2.start_line.cmp(&b.2.start_line))
        });
        hits.truncate(limit);
        hits.into_iter()
            .map(|(score, page, section)| {
                json!({
                    "path": page.path,
                    "location": format!("{}#{}", page.path, section.anchor),
                    "title": page.title,
                    "heading": section.heading,
                    "anchor": section.anchor,
                    "line": section.start_line,
                    "score": score,
                    "snippet": snippet(&page.section_text(section), &terms),
                    "summary": page.frontmatter.summary,
                })
            })
            .collect()
    }

    /// Searches source files, optionally restricted to one crate.
    pub fn search_source(
        &self,
        query: &str,
        crate_filter: Option<&str>,
        limit: usize,
    ) -> Vec<Value> {
        let terms = query_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let phrase = query.trim().to_lowercase();
        let mut hits: Vec<(i64, Value)> = Vec::new();
        for file in &self.sources {
            if let Some(filter) = crate_filter
                && !crate_matches(file, filter)
            {
                continue;
            }
            let lower = file.lower();
            let path_lower = file.path.to_lowercase();
            let mut score = 0_i64;
            for term in &terms {
                if path_lower.contains(term) {
                    score += 10;
                }
                score += (lower.matches(term.as_str()).count().min(50) as i64) * 2;
            }
            if score == 0 {
                continue;
            }
            if lower.contains(&phrase) {
                score += 10;
            }
            let line = file
                .lines
                .iter()
                .position(|line| {
                    let line = line.to_lowercase();
                    terms.iter().any(|term| line.contains(term))
                })
                .map(|index| index + 1)
                .unwrap_or(1);
            let snippet = snippet(&file.text(), &terms);
            hits.push((
                score,
                json!({
                    "path": file.path,
                    "location": format!("{}:{}", file.path, line),
                    "crate": file.crate_name,
                    "line": line,
                    "score": score,
                    "snippet": snippet,
                }),
            ));
        }
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                a.1["path"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(b.1["path"].as_str().unwrap_or_default())
            })
        });
        hits.truncate(limit);
        hits.into_iter().map(|(_, hit)| hit).collect()
    }
}

fn score_doc(page: &DocPage, section: &DocSection, terms: &[String], phrase: &str) -> i64 {
    let heading = section.heading.to_lowercase();
    let title = page.title.to_lowercase();
    let tags = page.frontmatter.tags.join(" ").to_lowercase();
    let summary = page
        .frontmatter
        .summary
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let body = page.section_text(section).to_lowercase();
    let mut score = 0_i64;
    for term in terms {
        if heading.contains(term.as_str()) {
            score += 12;
        }
        if title.contains(term.as_str()) {
            score += 8;
        }
        if tags.contains(term.as_str()) {
            score += 6;
        }
        if summary.contains(term.as_str()) {
            score += 5;
        }
        score += (body.matches(term.as_str()).count().min(20) as i64).max(0);
    }
    if !phrase.is_empty() {
        if heading.contains(phrase) {
            score += 10;
        }
        if body.contains(phrase) {
            score += 5;
        }
    }
    score
}

fn query_terms(query: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut terms = Vec::new();
    for term in query
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
    {
        if seen.insert(term.clone()) {
            terms.push(term);
        }
    }
    terms
}

fn snippet(text: &str, terms: &[String]) -> String {
    let lower = text.to_lowercase();
    let byte_position = terms.iter().filter_map(|term| lower.find(term)).min();
    let characters: Vec<char> = text.chars().collect();
    let center = byte_position
        .map(|position| lower[..position].chars().count())
        .unwrap_or(0)
        .min(characters.len());
    let start = center.saturating_sub(60);
    let end = (start + 160).min(characters.len());
    let mut out: String = characters[start..end].iter().collect();
    out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        out.insert(0, '…');
    }
    if end < characters.len() {
        out.push('…');
    }
    out
}

fn crate_matches(file: &SourceFile, filter: &str) -> bool {
    file.crate_name
        .as_deref()
        .is_some_and(|name| name.eq_ignore_ascii_case(filter))
        || file.path.starts_with(&format!("crates/{filter}/"))
        || file.path.starts_with(&format!("workbench/{filter}/"))
}
