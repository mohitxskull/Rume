//! Minimal, safe Markdown to HTML rendering for the docs site.
//!
//! Supports headings, paragraphs, emphasis, inline code, fenced code, links,
//! images, unordered and ordered lists, blockquotes, horizontal rules, and
//! pipe tables. Raw HTML in the source is always escaped: only the tags this
//! renderer emits reach the output, so page content can never inject markup.

use std::collections::BTreeMap;

use crate::slugify;
use rume_foundation::util::html::escape_html;

/// Renders one Markdown document to HTML.
pub fn render_markdown(markdown: &str) -> String {
    Renderer::default().blocks(markdown)
}

#[derive(Default)]
struct Renderer {
    anchors: BTreeMap<String, usize>,
}

impl Renderer {
    fn blocks(&mut self, markdown: &str) -> String {
        let lines: Vec<&str> = markdown.lines().collect();
        let mut out = String::new();
        let mut index = 0;

        while index < lines.len() {
            let line = lines[index];
            let trimmed = line.trim();

            if trimmed.is_empty() {
                index += 1;
                continue;
            }

            if let Some(fence) = Fence::parse(line) {
                index += 1;
                let mut code = String::new();
                while index < lines.len() && !fence.closes(lines[index]) {
                    code.push_str(lines[index]);
                    code.push('\n');
                    index += 1;
                }
                if index < lines.len() {
                    index += 1;
                }
                out.push_str("<pre><code");
                if let Some(language) = fence.language() {
                    out.push_str(" class=\"language-");
                    out.push_str(&escape_html(language));
                    out.push('"');
                }
                out.push('>');
                out.push_str(&escape_html(&code));
                out.push_str("</code></pre>\n");
                continue;
            }

            if let Some((level, text)) = heading(line) {
                let anchor = self.anchor(text);
                out.push_str(&format!("<h{level} id=\"{anchor}\">"));
                out.push_str(&self.inline(text, 0));
                out.push_str(&format!("</h{level}>\n"));
                index += 1;
                continue;
            }

            if is_rule(trimmed) {
                out.push_str("<hr>\n");
                index += 1;
                continue;
            }

            if trimmed.starts_with('>') {
                let mut inner = String::new();
                while index < lines.len() && lines[index].trim_start().starts_with('>') {
                    let rest = lines[index]
                        .trim_start()
                        .strip_prefix('>')
                        .unwrap_or_default();
                    inner.push_str(rest.strip_prefix(' ').unwrap_or(rest));
                    inner.push('\n');
                    index += 1;
                }
                out.push_str("<blockquote>\n");
                out.push_str(&self.blocks(&inner));
                out.push_str("</blockquote>\n");
                continue;
            }

            if is_table_start(&lines, index) {
                index = self.table(&lines, index, &mut out);
                continue;
            }

            if let Some((kind, _)) = list_item(line) {
                out.push_str(match kind {
                    ListKind::Unordered => "<ul>\n",
                    ListKind::Ordered => "<ol>\n",
                });
                while index < lines.len() {
                    let Some((item_kind, item)) = list_item(lines[index]) else {
                        break;
                    };
                    if item_kind != kind {
                        break;
                    }
                    let mut item = item.to_string();
                    index += 1;
                    while index < lines.len() {
                        let continuation = lines[index];
                        if continuation.trim().is_empty()
                            || list_item(continuation).is_some()
                            || (!continuation.starts_with("  ") && !continuation.starts_with('\t'))
                        {
                            break;
                        }
                        item.push(' ');
                        item.push_str(continuation.trim());
                        index += 1;
                    }
                    out.push_str("<li>");
                    out.push_str(&self.inline(&item, 0));
                    out.push_str("</li>\n");
                }
                out.push_str(match kind {
                    ListKind::Unordered => "</ul>\n",
                    ListKind::Ordered => "</ol>\n",
                });
                continue;
            }

            let mut paragraph = trimmed.to_string();
            index += 1;
            while index < lines.len() {
                let next = lines[index];
                if next.trim().is_empty() || starts_block(&lines, index) {
                    break;
                }
                paragraph.push(' ');
                paragraph.push_str(next.trim());
                index += 1;
            }
            out.push_str("<p>");
            out.push_str(&self.inline(&paragraph, 0));
            out.push_str("</p>\n");
        }

        out
    }

    fn table(&mut self, lines: &[&str], mut index: usize, out: &mut String) -> usize {
        let header = split_row(lines[index]);
        index += 2; // header and separator
        out.push_str("<div class=\"table-wrap\"><table>\n<thead><tr>");
        for cell in &header {
            out.push_str("<th scope=\"col\">");
            out.push_str(&self.inline(cell, 0));
            out.push_str("</th>");
        }
        out.push_str("</tr></thead>\n<tbody>\n");
        while index < lines.len() && !lines[index].trim().is_empty() && lines[index].contains('|') {
            let cells = split_row(lines[index]);
            out.push_str("<tr>");
            for cell in &cells {
                out.push_str("<td>");
                out.push_str(&self.inline(cell, 0));
                out.push_str("</td>");
            }
            out.push_str("</tr>\n");
            index += 1;
        }
        out.push_str("</tbody></table></div>\n");
        index
    }

    fn anchor(&mut self, text: &str) -> String {
        let base = slugify(text);
        let base = if base.is_empty() {
            "section".to_string()
        } else {
            base
        };
        let count = self.anchors.entry(base.clone()).or_insert(0);
        let anchor = if *count == 0 {
            base.clone()
        } else {
            format!("{base}-{count}")
        };
        *count += 1;
        anchor
    }

    fn inline(&self, text: &str, depth: usize) -> String {
        if depth > 8 {
            return escape_html(text).into_owned();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        let mut index = 0;

        while index < chars.len() {
            match chars[index] {
                '`' => {
                    let run = run_length(&chars, index, '`');
                    if let Some(end) = find_run(&chars, index + run, '`', run) {
                        let code: String = chars[index + run..end].iter().collect();
                        out.push_str("<code>");
                        out.push_str(&escape_html(code.trim_matches(' ')));
                        out.push_str("</code>");
                        index = end + run;
                    } else {
                        push_escaped(&mut out, &chars[index..index + run]);
                        index += run;
                    }
                }
                '!' if chars.get(index + 1) == Some(&'[') => {
                    if let Some((alt, destination, end)) = parse_link(&chars, index + 1)
                        && let Some(url) = safe_url(&destination)
                    {
                        out.push_str("<img src=\"");
                        out.push_str(&escape_html(&url));
                        out.push_str("\" alt=\"");
                        out.push_str(&escape_html(&alt));
                        out.push_str("\" loading=\"lazy\">");
                        index = end;
                        continue;
                    }
                    out.push('!');
                    index += 1;
                }
                '[' => {
                    if let Some((label, destination, end)) = parse_link(&chars, index)
                        && let Some(url) = safe_url(&destination)
                    {
                        out.push_str("<a href=\"");
                        out.push_str(&escape_html(&url));
                        out.push_str("\">");
                        out.push_str(&self.inline(&label, depth + 1));
                        out.push_str("</a>");
                        index = end;
                        continue;
                    }
                    out.push('[');
                    index += 1;
                }
                '*' | '_' => {
                    let marker = chars[index];
                    let run = if chars.get(index + 1) == Some(&marker) {
                        2
                    } else {
                        1
                    };
                    if let Some(end) = find_delimiter(&chars, index + run, marker, run) {
                        let inner: String = chars[index + run..end].iter().collect();
                        let tag = if run == 2 { "strong" } else { "em" };
                        out.push('<');
                        out.push_str(tag);
                        out.push('>');
                        out.push_str(&self.inline(&inner, depth + 1));
                        out.push_str("</");
                        out.push_str(tag);
                        out.push('>');
                        index = end + run;
                    } else {
                        push_escaped(&mut out, &chars[index..index + run]);
                        index += run;
                    }
                }
                '~' if chars.get(index + 1) == Some(&'~') => {
                    if let Some(end) = find_run(&chars, index + 2, '~', 2) {
                        let inner: String = chars[index + 2..end].iter().collect();
                        out.push_str("<del>");
                        out.push_str(&self.inline(&inner, depth + 1));
                        out.push_str("</del>");
                        index = end + 2;
                    } else {
                        out.push_str("~~");
                        index += 2;
                    }
                }
                '\\' if chars
                    .get(index + 1)
                    .is_some_and(|character| character.is_ascii_punctuation()) =>
                {
                    push_escaped(&mut out, &chars[index + 1..index + 2]);
                    index += 2;
                }
                '<' => {
                    if let Some(end) = chars[index..]
                        .iter()
                        .position(|character| *character == '>')
                    {
                        let inner: String = chars[index + 1..index + end].iter().collect();
                        if inner.starts_with("http://")
                            || inner.starts_with("https://")
                            || inner.starts_with("mailto:")
                        {
                            out.push_str("<a href=\"");
                            out.push_str(&escape_html(&inner));
                            out.push_str("\">");
                            out.push_str(&escape_html(&inner));
                            out.push_str("</a>");
                            index += end + 1;
                            continue;
                        }
                    }
                    push_escaped(&mut out, &chars[index..index + 1]);
                    index += 1;
                }
                character => {
                    push_escaped(&mut out, &[character]);
                    index += 1;
                }
            }
        }

        out
    }
}

struct Fence<'a> {
    marker: &'a str,
    info: &'a str,
}

impl<'a> Fence<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let trimmed = line.trim_start();
        for marker in ["```", "~~~"] {
            if let Some(rest) = trimmed.strip_prefix(marker) {
                return Some(Self {
                    marker,
                    info: rest.trim(),
                });
            }
        }
        None
    }

    fn closes(&self, line: &str) -> bool {
        line.trim_start().starts_with(self.marker)
    }

    fn language(&self) -> Option<&str> {
        let language = self.info.split_whitespace().next()?;
        if language.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '+')
        }) {
            Some(language)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListKind {
    Unordered,
    Ordered,
}

fn list_item(line: &str) -> Option<(ListKind, &str)> {
    let trimmed = line.trim_start();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return Some((ListKind::Unordered, rest.trim_start()));
        }
    }
    let digits = trimmed
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((ListKind::Ordered, rest.trim_start()));
        }
    }
    None
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let hashes = trimmed
        .chars()
        .take_while(|character| *character == '#')
        .count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim();
    if text.is_empty() {
        None
    } else {
        Some((hashes, text))
    }
}

fn is_rule(line: &str) -> bool {
    let compact: String = line
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    compact.len() >= 3
        && (compact.chars().all(|character| character == '-')
            || compact.chars().all(|character| character == '*')
            || compact.chars().all(|character| character == '_'))
}

fn starts_block(lines: &[&str], index: usize) -> bool {
    let line = lines[index];
    heading(line).is_some()
        || Fence::parse(line).is_some()
        || line.trim_start().starts_with('>')
        || list_item(line).is_some()
        || is_rule(line.trim())
        || is_table_start(lines, index)
}

fn is_table_start(lines: &[&str], index: usize) -> bool {
    lines.get(index).is_some_and(|line| line.contains('|'))
        && lines
            .get(index + 1)
            .is_some_and(|line| table_columns(line).is_some())
}

fn table_columns(line: &str) -> Option<usize> {
    if !line.contains('|') {
        return None;
    }
    let cells = split_row(line);
    if cells.is_empty() {
        return None;
    }
    for cell in &cells {
        let cell = cell.trim();
        let dashes = cell.trim_matches(':');
        if dashes.len() < 3 || !dashes.chars().all(|character| character == '-') {
            return None;
        }
    }
    Some(cells.len())
}

fn split_row(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    line.split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn run_length(chars: &[char], start: usize, marker: char) -> usize {
    chars[start..]
        .iter()
        .take_while(|character| **character == marker)
        .count()
}

fn find_run(chars: &[char], start: usize, marker: char, run: usize) -> Option<usize> {
    let mut index = start;
    while index + run <= chars.len() {
        if (0..run).all(|offset| chars[index + offset] == marker) {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn find_delimiter(chars: &[char], start: usize, marker: char, run: usize) -> Option<usize> {
    let mut index = start;
    while index + run <= chars.len() {
        let matches = (0..run).all(|offset| chars[index + offset] == marker);
        if matches {
            let before = index == 0 || chars[index - 1] != marker;
            let after = index + run == chars.len() || chars[index + run] != marker;
            if run == 2 || (before && after) {
                return Some(index);
            }
            index += run;
        } else {
            index += 1;
        }
    }
    None
}

fn parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    if chars.get(start) != Some(&'[') {
        return None;
    }
    let close = find_unescaped(chars, start + 1, ']')?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let end = find_unescaped(chars, close + 2, ')')?;
    let label: String = chars[start + 1..close].iter().collect();
    let destination: String = chars[close + 2..end].iter().collect();
    Some((label, destination, end + 1))
}

fn find_unescaped(chars: &[char], start: usize, target: char) -> Option<usize> {
    let mut index = start;
    while index < chars.len() {
        if chars[index] == '\\' {
            index += 2;
            continue;
        }
        if chars[index] == target {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn safe_url(raw: &str) -> Option<String> {
    let url = raw.split_whitespace().next()?.trim();
    if url.is_empty() {
        return None;
    }
    // Why: one audited URL policy for docs, views, and html!; the old local
    // allowlist accepted protocol-relative `//evil.com` as a path.
    rume_foundation::util::html::is_safe_href(url).then(|| url.to_string())
}

fn push_escaped(out: &mut String, chars: &[char]) {
    let text: String = chars.iter().collect();
    out.push_str(&escape_html(&text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_reject_protocol_relative_and_executable_schemes() {
        let html = render_markdown(
            "[a](//evil.com) [b](javascript:alert(1)) [c](/\\evil.com) [d](https://ok.example)\n",
        );
        assert!(!html.contains("href=\"//evil.com\""), "{html}");
        assert!(!html.contains("href=\"javascript:"), "{html}");
        assert!(!html.contains("href=\"/\\evil.com\""), "{html}");
        assert!(html.contains("href=\"https://ok.example\""), "{html}");
    }

    #[test]
    fn renders_headings_paragraphs_lists_and_code() {
        let html = render_markdown(
            "# Title\n\nHello **world** and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n",
        );
        assert!(html.contains("<h1 id=\"title\">Title</h1>"));
        assert!(html.contains("<p>Hello <strong>world</strong> and <code>code</code>.</p>"));
        assert!(html.contains("<ul>\n<li>one</li>\n<li>two</li>\n</ul>"));
        assert!(html.contains("<pre><code class=\"language-rust\">fn main() {}\n</code></pre>"));
    }

    #[test]
    fn escapes_raw_html_and_unsafe_links() {
        let html = render_markdown(
            "<script>alert('x')</script>\n\n[click](javascript:alert(1))\n\n[ok](https://example.com)\n",
        );
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("href=\"javascript:"));
        assert!(html.contains("href=\"https://example.com\""));
    }

    #[test]
    fn renders_tables_and_deduplicates_anchors() {
        let html = render_markdown("## Same\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n## Same\n");
        assert!(html.contains("<table>"));
        assert!(html.contains("<th scope=\"col\">A</th>"));
        assert!(html.contains("<td>1</td>"));
        assert!(html.contains("id=\"same\""));
        assert!(html.contains("id=\"same-1\""));
    }

    #[test]
    fn code_fences_do_not_render_inline_markup() {
        let html = render_markdown("```\n<script>*not emphasis*</script>\n```\n");
        assert!(html.contains("&lt;script&gt;*not emphasis*&lt;/script&gt;"));
        assert!(!html.contains("<em>"));
    }
}
