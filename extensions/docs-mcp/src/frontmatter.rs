//! Lenient YAML frontmatter parsing for Markdown documentation pages.
//!
//! The docs contract is a small subset of YAML (`key: value`, inline lists,
//! quoted or bare scalars). Unknown keys, malformed lines, and a missing
//! closing delimiter are tolerated: a page without valid frontmatter is still
//! indexed using its first Markdown heading as the title.

/// Metadata declared in a page's leading `---` block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frontmatter {
    /// Human-readable page title.
    pub title: Option<String>,
    /// One-sentence page description.
    pub description: Option<String>,
    /// Lowercase topic tags.
    pub tags: Vec<String>,
    /// Agent-facing summary.
    pub summary: Option<String>,
    /// Docs contract version (not the crate version).
    pub version: Option<String>,
    /// Owning crate, `rume`, or `tooling`.
    pub crate_name: Option<String>,
    /// Stable capability identifier.
    pub capability: Option<String>,
}

/// Parses leading frontmatter from page lines.
///
/// Returns the metadata and the 0-based line index where the Markdown body
/// starts. When no complete `---` block is present, returns the default
/// metadata and `0`.
pub fn parse(lines: &[String]) -> (Frontmatter, usize) {
    let mut front = Frontmatter::default();
    if lines.first().map(|line| line.trim_end()) != Some("---") {
        return (front, 0);
    }
    let Some(offset) = lines
        .iter()
        .skip(1)
        .position(|line| line.trim_end() == "---")
    else {
        return (front, 0);
    };
    let end = offset + 1;

    for line in &lines[1..end] {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "title" => front.title = Some(unquote(value)),
            "description" => front.description = Some(unquote(value)),
            "tags" => front.tags = parse_list(value),
            "summary" => front.summary = Some(unquote(value)),
            "version" => front.version = Some(unquote(value)),
            "crate" => front.crate_name = Some(unquote(value)),
            "capability" => front.capability = Some(unquote(value)),
            _ => {}
        }
    }

    (front, end + 1)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.trim().to_string();
        }
    }
    value.to_string()
}

fn parse_list(value: &str) -> Vec<String> {
    let inner = value
        .trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(value);
    inner
        .split(',')
        .map(|item| unquote(item.trim()))
        .filter(|item| !item.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn parses_known_fields_and_body_offset() {
        let text = lines(
            "---\ntitle: Routing\ndescription: Routes.\ntags: [routing, handlers]\ncrate: rume-http\nversion: 0.1\nsummary: How routing works.\nunknown: ignored\n---\n\n# Routing\n",
        );
        let (front, body_start) = parse(&text);
        assert_eq!(front.title.as_deref(), Some("Routing"));
        assert_eq!(front.tags, ["routing", "handlers"]);
        assert_eq!(front.crate_name.as_deref(), Some("rume-http"));
        assert_eq!(front.version.as_deref(), Some("0.1"));
        assert_eq!(body_start, 9);
        assert_eq!(text[body_start + 1], "# Routing");
    }

    #[test]
    fn missing_or_unterminated_frontmatter_is_lenient() {
        let (front, start) = parse(&lines("# Just a heading\n"));
        assert_eq!(front, Frontmatter::default());
        assert_eq!(start, 0);

        let (front, start) = parse(&lines("---\ntitle: Broken\n\n# Body\n"));
        assert_eq!(front, Frontmatter::default());
        assert_eq!(start, 0);
    }

    #[test]
    fn handles_quotes_and_malformed_lines() {
        let (front, _) = parse(&lines(
            "---\ntitle: \"Quoted: title\"\ntags: routing, http\nbroken line\n---\nbody\n",
        ));
        assert_eq!(front.title.as_deref(), Some("Quoted: title"));
        assert_eq!(front.tags, ["routing", "http"]);
    }
}
