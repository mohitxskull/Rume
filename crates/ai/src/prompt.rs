//! Prompt assembly and documentation ranking for `rume ai:prompt`.
//!
//! Ranking is a pure keyword match over document headings, body text, and
//! paths, so the same request and docs tree always select the same pages.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use rume_manifest::Manifest;

use crate::context::render_context;
use crate::rules::{RuleFormat, conventions};

/// Maximum number of documentation pages selected automatically.
pub const MAX_AUTO_DOCS: usize = 3;

/// Words too common to identify a documentation topic.
const STOPWORDS: &[&str] = &[
    "add", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "how",
    "in", "into", "is", "it", "make", "my", "new", "no", "not", "of", "on", "or", "our", "should",
    "that", "the", "this", "to", "use", "using", "what", "when", "where", "which", "why", "with",
];

/// Renders a complete prompt from the request, project context, conventions,
/// and explicitly selected documentation.
pub fn render_prompt(
    manifest: &Manifest,
    request: &str,
    format: RuleFormat,
    docs: &[(String, String)],
) -> String {
    let mut out = String::new();
    out.push_str("# Rume prompt\n\n## Request\n\n");
    out.push_str(request.trim());
    out.push_str("\n\n## Project context\n\n");
    out.push_str(&render_context(manifest));
    out.push_str("\n## Rume conventions\n\n");
    let _ = writeln!(out, "_Rule format: `{}`._\n", format.as_str());
    out.push_str(&conventions(manifest));
    if !docs.is_empty() {
        out.push_str("\n## Included documentation\n");
        for (path, content) in docs {
            let _ = write!(out, "\n### `{path}`\n\n");
            out.push_str(content.trim());
            out.push('\n');
        }
    }
    out
}

/// Ranks documentation pages against a request and returns at most
/// [`MAX_AUTO_DOCS`] paths, best match first.
///
/// Pages with no keyword match are never returned. Ties break on path so the
/// selection is deterministic.
pub fn rank_docs(request: &str, pages: &[(String, String)]) -> Vec<String> {
    let keywords = keywords(request);
    if keywords.is_empty() {
        return Vec::new();
    }

    let mut scored: Vec<(usize, &str)> = pages
        .iter()
        .filter_map(|(path, content)| {
            let score = score_page(&keywords, path, content);
            (score > 0).then_some((score, path.as_str()))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(MAX_AUTO_DOCS)
        .map(|(_, path)| path.to_string())
        .collect()
}

fn keywords(request: &str) -> Vec<String> {
    let mut words = BTreeSet::new();
    for raw in request
        .to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
    {
        let word = raw.trim_matches(|c| c == '_' || c == '-');
        if word.chars().count() >= 3 && !STOPWORDS.contains(&word) {
            words.insert(word.to_string());
        }
    }
    words.into_iter().collect()
}

fn score_page(keywords: &[String], path: &str, content: &str) -> usize {
    let headings = headings(content);
    let body = content.to_lowercase();
    let path = path.to_lowercase();
    let mut score = 0;
    for keyword in keywords {
        if headings.contains(keyword.as_str()) {
            score += 8;
        } else if body.contains(keyword.as_str()) {
            score += 2;
        }
        if path.contains(keyword.as_str()) {
            score += 3;
        }
    }
    score
}

fn headings(content: &str) -> String {
    let mut text = String::new();
    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            text.push_str(trimmed.trim_start_matches('#').trim());
            text.push(' ');
        }
    }
    text.to_lowercase()
}

#[cfg(test)]
mod tests {
    use rume_manifest::{ManifestBuilder, ModuleEntry, ProjectInfo, RouteEntry};

    use super::*;

    fn manifest() -> Manifest {
        ManifestBuilder::new(ProjectInfo::new("demo").with_dialect("sqlite"))
            .module(ModuleEntry::new("orders").with_routes(["orders.index"]))
            .route(
                RouteEntry::new("GET", "/orders")
                    .named("orders.index")
                    .in_module("orders"),
            )
            .build()
            .expect("valid manifest")
    }

    fn page(path: &str, content: &str) -> (String, String) {
        (path.to_string(), content.to_string())
    }

    #[test]
    fn prompt_contains_request_context_conventions_and_docs() {
        let docs = vec![page(
            "docs/guides/routing.md",
            "# Routing\n\nRegister routes in a module.",
        )];
        let text = render_prompt(&manifest(), "add an endpoint", RuleFormat::Agents, &docs);

        assert!(text.contains("add an endpoint"));
        assert!(text.contains("## Project context"));
        assert!(text.contains("`orders`"));
        assert!(text.contains("## Rume conventions"));
        assert!(text.contains("_Rule format: `agents`._"));
        assert!(text.contains("AppError"));
        assert!(text.contains("## Included documentation"));
        assert!(text.contains("### `docs/guides/routing.md`"));
        assert!(text.contains("Register routes in a module."));
    }

    #[test]
    fn prompt_without_docs_omits_the_documentation_section() {
        let text = render_prompt(&manifest(), "add an endpoint", RuleFormat::Claude, &[]);
        assert!(!text.contains("## Included documentation"));
        assert!(text.contains("_Rule format: `claude`._"));
    }

    #[test]
    fn rank_docs_prefers_heading_matches_and_caps_results() {
        let pages = vec![
            page(
                "docs/guides/routing.md",
                "# Routing\n\nAdd a route to a module.",
            ),
            page("docs/guides/sql.md", "# SQL\n\nBind parameters."),
            page("docs/guides/testing.md", "# Testing\n\nNo sleeps."),
            page(
                "docs/guides/errors.md",
                "# Error handling\n\nReturn AppError.",
            ),
            page("docs/guides/misc.md", "# Misc\n\nNothing relevant."),
        ];

        let ranked = rank_docs("add a route", &pages);
        assert_eq!(
            ranked.first().map(String::as_str),
            Some("docs/guides/routing.md")
        );
        assert!(ranked.len() <= MAX_AUTO_DOCS);
        assert!(!ranked.contains(&"docs/guides/misc.md".to_string()));
    }

    #[test]
    fn rank_docs_is_deterministic_and_empty_without_keywords() {
        let pages = vec![
            page("docs/b.md", "# Route\n\nroute"),
            page("docs/a.md", "# Route\n\nroute"),
        ];
        assert_eq!(
            rank_docs("route", &pages),
            vec!["docs/a.md".to_string(), "docs/b.md".to_string()]
        );
        assert!(rank_docs("an a of", &pages).is_empty());
        assert!(rank_docs("", &pages).is_empty());
    }
}
