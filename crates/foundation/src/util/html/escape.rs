use std::borrow::Cow;

/// Escapes HTML special characters (`&`, `<`, `>`, `"`, `'`) for safe embedding
/// in HTML text nodes and double-quoted attribute values.
///
/// This is **not** a general-purpose encoder for unquoted HTML attributes, `<script>` /
/// JavaScript blocks, CSS, or `javascript:` URLs; those contexts require context-specific
/// encoding or validation.
///
/// Features a fast-path scan: if no special characters are found (the common case
/// for clean inputs), it returns `Cow::Borrowed` with zero allocations.
///
/// # Examples
///
/// ```
/// use rume_foundation::util::html::escape_html;
///
/// assert_eq!(escape_html("Hello World"), "Hello World");
/// assert_eq!(
///     escape_html("<script>alert('xss')</script>"),
///     "&lt;script&gt;alert(&#x27;xss&#x27;)&lt;/script&gt;"
/// );
/// ```
pub fn escape_html(input: &str) -> Cow<'_, str> {
    let needs_escape = input
        .bytes()
        .any(|b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''));

    if !needs_escape {
        return Cow::Borrowed(input);
    }

    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    Cow::Owned(out)
}

/// The safety class of an `href` value, as determined by [`classify_href`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HrefClass<'a> {
    /// An absolute URL with a scheme (the text before the first `:`).
    ///
    /// The scheme is returned exactly as written; compare it
    /// case-insensitively.
    Absolute {
        /// Scheme without its trailing `:`.
        scheme: &'a str,
    },
    /// A relative reference (path, query or fragment) with no authority.
    Relative,
}

/// Classifies `href` for safe embedding in an HTML link or asset URL.
///
/// Returns `None` for values that are empty, contain whitespace, control
/// characters or a backslash, start with `//` (protocol-relative), or start
/// with a syntactically invalid scheme. Browsers treat `\` as `/` for special
/// schemes, so a backslash can smuggle an authority into a URL that looks
/// relative.
pub fn classify_href(href: &str) -> Option<HrefClass<'_>> {
    if href.is_empty()
        || href
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return None;
    }
    // `//host` is protocol-relative: the browser takes `host` as the authority.
    if href.starts_with("//") {
        return None;
    }
    let delimiter = href.find(['/', '?', '#']);
    if let Some(colon) = href.find(':') {
        // Only a `:` before the first `/`, `?` or `#` introduces a scheme;
        // everything after those delimiters is path, query or fragment text.
        if delimiter.is_none_or(|delimiter| colon < delimiter) {
            let scheme = &href[..colon];
            let mut chars = scheme.chars();
            let valid = chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
                && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'));
            if !valid {
                return None;
            }
            return Some(HrefClass::Absolute { scheme });
        }
    }
    Some(HrefClass::Relative)
}

/// Schemes that [`is_safe_href`] allows for absolute URLs.
const ALLOWED_HREF_SCHEMES: &[&str] = &["http", "https", "mailto", "tel"];

/// Whether `href` is a relative path/anchor or an allowlisted absolute scheme.
///
/// This is the link policy on top of [`classify_href`]: protocol-relative URLs
/// (`//host`, `/\host`, `\\host`) and executable schemes (`javascript:`,
/// `data:`, `vbscript:`) are rejected.
pub fn is_safe_href(href: &str) -> bool {
    match classify_href(href) {
        Some(HrefClass::Relative) => true,
        Some(HrefClass::Absolute { scheme }) => ALLOWED_HREF_SCHEMES
            .iter()
            .any(|allowed| scheme.eq_ignore_ascii_case(allowed)),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn escape_html_clean_input_borrows() {
        let input = "clean input 123";
        let res = escape_html(input);
        assert!(matches!(res, Cow::Borrowed(_)));
        assert_eq!(res, input);
    }

    #[test]
    fn is_safe_href_rejects_executable_schemes() {
        for unsafe_href in [
            "javascript:alert(1)",
            "  JaVaScRiPt:1",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "//evil.com",
            "/\\evil.com",
            "\\evil.com",
            "\\/evil.example",
            "\\\\evil.example",
            "http:\\evil.example",
            "",
        ] {
            assert!(
                !is_safe_href(unsafe_href),
                "{unsafe_href:?} must be rejected"
            );
        }
        for safe in [
            "https://example.com/x",
            "http://example.com",
            "HTTP://example.com",
            "mailto:a@b.c",
            "tel:+1-555-0100",
            "/path",
            "./rel",
            "../up",
            "#frag",
            "?q=1",
            "plain",
            "a/b:c",
        ] {
            assert!(is_safe_href(safe), "{safe:?} must be allowed");
        }
    }

    proptest! {
        #[test]
        fn classifier_accepts_only_authority_free_or_scheme_urls(href in ".*") {
            if let Some(class) = classify_href(&href) {
                prop_assert!(!href.chars().any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\'));
                prop_assert!(!href.starts_with("//"));
                if let HrefClass::Absolute { scheme } = class {
                    prop_assert!(scheme.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic()));
                }
            }
        }

        #[test]
        fn safe_hrefs_have_allowed_scheme_or_empty_authority(href in ".*") {
            if is_safe_href(&href) {
                match classify_href(&href).expect("an accepted href classifies") {
                    HrefClass::Relative => {
                        prop_assert!(!href.starts_with("//"));
                        prop_assert!(!href.contains('\\'));
                    }
                    HrefClass::Absolute { scheme } => {
                        prop_assert!(
                            ALLOWED_HREF_SCHEMES
                                .iter()
                                .any(|allowed| scheme.eq_ignore_ascii_case(allowed)),
                            "unexpected scheme {scheme:?} for {href:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn escape_html_escapes_entities() {
        assert_eq!(
            escape_html("a & b < c > d \"e\" 'f'"),
            "a &amp; b &lt; c &gt; d &quot;e&quot; &#x27;f&#x27;"
        );
    }
}
