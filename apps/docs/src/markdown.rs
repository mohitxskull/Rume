//! Safe Markdown to HTML rendering for the docs site.
//!
//! Built on `pulldown-cmark` with GitHub-flavoured tables and strikethrough.
//! Raw HTML in the source is always escaped: only the tags this renderer emits
//! reach the output, so page content can never inject markup. Link and image
//! destinations go through the shared `is_safe_href` policy.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd};
use rume_foundation::util::html::{escape_html, is_safe_href};

use crate::slugify;

/// Renders one Markdown document to HTML.
pub fn render_markdown(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);

    let mut renderer = Renderer::default();
    for event in Parser::new_ext(markdown, options) {
        renderer.event(event);
    }
    renderer.out
}

#[derive(Default)]
struct Renderer {
    out: String,
    anchors: BTreeMap<String, usize>,
    /// Open heading: `(level, rendered inline HTML, plain text)`.
    heading: Option<(u8, String, String)>,
    /// Whether the current table section is a header row.
    table_head: bool,
    /// One entry per open link: whether its `<a>` tag was emitted.
    links: Vec<bool>,
    /// Depth of images whose tags are suppressed (unsafe destination).
    skipped_images: usize,
    /// One entry per open list: `Some(start)` for ordered lists.
    lists: Vec<Option<u64>>,
}

impl Renderer {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(code) => {
                let _ = write!(self.target(), "<code>{}</code>", escape_html(&code));
            }
            Event::Html(html) | Event::InlineHtml(html) => self.text(&html),
            Event::SoftBreak => self.target().push('\n'),
            Event::HardBreak => self.target().push_str("<br>\n"),
            Event::Rule => self.out.push_str("<hr>\n"),
            Event::TaskListMarker(checked) => {
                let checked = if checked { " checked" } else { "" };
                let _ = write!(
                    self.target(),
                    "<input type=\"checkbox\" disabled{checked}> "
                );
            }
            Event::FootnoteReference(name) => {
                let _ = write!(self.target(), "<sup>{}</sup>", escape_html(&name));
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => self.text(&math),
        }
    }

    /// Writes to the heading buffer while a heading is open, else to `out`.
    fn target(&mut self) -> &mut String {
        match &mut self.heading {
            Some((_, html, _)) => html,
            None => &mut self.out,
        }
    }

    fn text(&mut self, text: &CowStr<'_>) {
        if self.skipped_images > 0 {
            return;
        }
        if let Some((_, _, plain)) = &mut self.heading {
            plain.push_str(text);
        }
        let escaped = escape_html(text);
        self.target().push_str(&escaped);
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.out.push_str("<p>"),
            Tag::Heading { level, .. } => {
                self.heading = Some((level as u8, String::new(), String::new()));
            }
            Tag::BlockQuote(_) => self.out.push_str("<blockquote>\n"),
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .filter(|language| !language.is_empty())
                        .map(str::to_string),
                    CodeBlockKind::Indented => None,
                };
                match language {
                    Some(language) => {
                        let _ = write!(
                            self.out,
                            "<pre><code class=\"language-{}\">",
                            escape_html(&language)
                        );
                    }
                    None => self.out.push_str("<pre><code>"),
                }
            }
            Tag::List(start) => {
                self.lists.push(start);
                self.out
                    .push_str(if start.is_some() { "<ol>\n" } else { "<ul>\n" });
            }
            Tag::Item => match self.lists.last_mut() {
                Some(Some(ordinal)) => {
                    let _ = write!(self.out, "<li value=\"{ordinal}\">");
                    *ordinal += 1;
                }
                _ => self.out.push_str("<li>"),
            },
            Tag::Table(_) => self.out.push_str("<table>\n"),
            Tag::TableHead => {
                self.table_head = true;
                self.out.push_str("<thead>\n<tr>\n");
            }
            Tag::TableRow => self.out.push_str("<tr>\n"),
            Tag::TableCell => {
                if self.table_head {
                    self.out.push_str("<th scope=\"col\">");
                } else {
                    self.out.push_str("<td>");
                }
            }
            Tag::Emphasis => self.target().push_str("<em>"),
            Tag::Strong => self.target().push_str("<strong>"),
            Tag::Strikethrough => self.target().push_str("<del>"),
            Tag::Link { dest_url, .. } => {
                let safe = is_safe_href(&dest_url);
                self.links.push(safe);
                if safe {
                    let _ = write!(self.target(), "<a href=\"{}\">", escape_html(&dest_url));
                }
            }
            Tag::Image { dest_url, .. } => {
                let safe = is_safe_href(&dest_url);
                if safe {
                    let _ = write!(
                        self.target(),
                        "<img src=\"{}\" alt=\"",
                        escape_html(&dest_url)
                    );
                } else {
                    self.skipped_images += 1;
                }
            }
            Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::MetadataBlock(_)
            | Tag::Superscript
            | Tag::Subscript => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.out.push_str("</p>\n"),
            TagEnd::Heading(level) => {
                let level = level as u8;
                if let Some((_, html, plain)) = self.heading.take() {
                    let anchor = self.anchor(&plain);
                    let _ = writeln!(self.out, "<h{level} id=\"{anchor}\">{html}</h{level}>");
                }
            }
            TagEnd::BlockQuote(_) => self.out.push_str("</blockquote>\n"),
            TagEnd::CodeBlock => self.out.push_str("</code></pre>\n"),
            TagEnd::List(_) => {
                let ordered = matches!(self.lists.pop(), Some(Some(_)));
                self.out
                    .push_str(if ordered { "</ol>\n" } else { "</ul>\n" });
            }
            TagEnd::Item => self.out.push_str("</li>\n"),
            TagEnd::Table => self.out.push_str("</table>\n"),
            TagEnd::TableHead => {
                self.table_head = false;
                self.out.push_str("</tr>\n</thead>\n");
            }
            TagEnd::TableRow => self.out.push_str("</tr>\n"),
            TagEnd::TableCell => {
                let cell = if self.table_head { "th" } else { "td" };
                let _ = write!(self.out, "</{cell}>");
            }
            TagEnd::Emphasis => self.out.push_str("</em>"),
            TagEnd::Strong => self.out.push_str("</strong>"),
            TagEnd::Strikethrough => self.out.push_str("</del>"),
            TagEnd::Link => {
                if self.links.pop().unwrap_or(false) {
                    self.out.push_str("</a>");
                }
            }
            TagEnd::Image => {
                if self.skipped_images > 0 {
                    self.skipped_images -= 1;
                } else {
                    self.out.push_str("\">");
                }
            }
            _ => {}
        }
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
        assert!(html.contains("<h1 id=\"title\">Title</h1>"), "{html}");
        assert!(
            html.contains("<p>Hello <strong>world</strong> and <code>code</code>.</p>"),
            "{html}"
        );
        assert!(
            html.contains("<ul>\n<li>one</li>\n<li>two</li>\n</ul>"),
            "{html}"
        );
        assert!(
            html.contains("<pre><code class=\"language-rust\">fn main() {}\n</code></pre>"),
            "{html}"
        );
    }

    #[test]
    fn escapes_raw_html_and_unsafe_links() {
        let html = render_markdown(
            "<script>alert('x')</script>\n\n[click](javascript:alert(1))\n\n[ok](https://example.com)\n",
        );
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
        assert!(!html.contains("href=\"javascript:"), "{html}");
        assert!(html.contains("href=\"https://example.com\""), "{html}");
    }

    #[test]
    fn renders_tables_and_deduplicates_anchors() {
        let html = render_markdown("## Same\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n## Same\n");
        assert!(html.contains("<table>"), "{html}");
        assert!(
            html.contains("<th scope=\"col\">A</th>") || html.contains("<th>A</th>"),
            "{html}"
        );
        assert!(html.contains("<td>1</td>"), "{html}");
        assert!(html.contains("id=\"same\""), "{html}");
        assert!(html.contains("id=\"same-1\""), "{html}");
    }

    #[test]
    fn code_fences_do_not_render_inline_markup() {
        let html = render_markdown("```\n<script>*not emphasis*</script>\n```\n");
        assert!(
            html.contains("&lt;script&gt;*not emphasis*&lt;/script&gt;"),
            "{html}"
        );
        assert!(!html.contains("<em>"), "{html}");
    }

    #[test]
    fn snake_case_ids_are_not_emphasis() {
        let html = render_markdown("Use `order_id` and `user_id` here.\n");
        assert!(!html.contains("<em>"), "{html}");
        assert!(html.contains("<code>order_id</code>"), "{html}");
    }

    #[test]
    fn pipes_inside_inline_code_stay_intact() {
        let html = render_markdown("The type is `Result<T, E>` or `a | b`.\n");
        assert!(html.contains("<code>a | b</code>"), "{html}");
    }

    #[test]
    fn unsafe_images_drop_the_alt_text() {
        let html = render_markdown("![alt](javascript:alert(1)) ![ok](/image.png)\n");
        assert!(!html.contains("javascript:"), "{html}");
        assert!(!html.contains("alt=\"alt\""), "{html}");
        assert!(
            html.contains("<img src=\"/image.png\" alt=\"ok\">"),
            "{html}"
        );
    }
}
