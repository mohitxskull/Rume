/// Maximum bytes inspected during text/markup MIME sniffing (8 KiB).
const TEXT_SNIFF_WINDOW_BYTES: usize = 8192;

/// Maximum raw bytes decoded when normalizing UTF-16 BOM payloads for markup sniffing.
const MAX_UTF16_SNIFF_BYTES: usize = 256 * 1024;

fn decode_utf16_bom(bytes: &[u8]) -> Option<Vec<u8>> {
    let (le, body) = if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        (true, rest)
    } else {
        let rest = bytes.strip_prefix(b"\xFE\xFF")?;
        (false, rest)
    };
    let bounded = &body[..body.len().min(MAX_UTF16_SNIFF_BYTES)];
    let units: Vec<u16> = bounded
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[a, b]| {
            if le {
                u16::from_le_bytes([a, b])
            } else {
                u16::from_be_bytes([a, b])
            }
        })
        .collect();
    Some(String::from_utf16_lossy(&units).into_bytes())
}

/// Skips a `<!DOCTYPE ...>` declaration including any `[ ... ]` internal subset containing
/// nested `<!ENTITY ...>` / `<!-- ... -->` declarations (`P2-09`).
fn skip_doctype_declaration(slice: &[u8]) -> Option<&[u8]> {
    if slice.len() < 9 || !slice[..9].eq_ignore_ascii_case(b"<!doctype") {
        return None;
    }
    let mut i = 9;
    let mut bracket_depth: usize = 0;
    let mut quote: Option<u8> = None;
    while i < slice.len() {
        let b = slice[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if slice[i..].starts_with(b"<!--") {
            if let Some(end_rel) = slice[i + 4..].windows(3).position(|w| w == b"-->") {
                i += 4 + end_rel + 3;
                continue;
            }
            return None;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'[' => bracket_depth = bracket_depth.saturating_add(1),
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'>' if bracket_depth == 0 => return Some(&slice[i + 1..]),
            _ => {}
        }
        i += 1;
    }
    None
}

struct StrippedProlog<'a> {
    rest: &'a [u8],
    saw_xml_prolog: bool,
    saw_html_doctype: bool,
}

fn strip_leading_ws_and_prolog(mut slice: &[u8]) -> StrippedProlog<'_> {
    let mut saw_xml_prolog = false;
    let mut saw_html_doctype = false;
    loop {
        while let Some((&b, rest)) = slice.split_first() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c') {
                slice = rest;
            } else {
                break;
            }
        }
        if let Some(after_open) = slice.strip_prefix(b"<!--")
            && let Some(end_idx) = after_open.windows(3).position(|w| w == b"-->")
        {
            slice = &after_open[end_idx + 3..];
            continue;
        }
        if let Some(after_pi) = slice.strip_prefix(b"<?")
            && let Some(end_idx) = after_pi.windows(2).position(|w| w == b"?>")
        {
            if slice.len() >= 5 && slice[..5].eq_ignore_ascii_case(b"<?xml") {
                saw_xml_prolog = true;
            }
            slice = &after_pi[end_idx + 2..];
            continue;
        }
        if slice.len() >= 9 && slice[..9].eq_ignore_ascii_case(b"<!doctype") {
            let after_kw = &slice[9..];
            let ws_skipped = after_kw
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c'))
                .map(|idx| &after_kw[idx..])
                .unwrap_or(&[]);
            if ws_skipped.len() >= 4
                && ws_skipped[..4].eq_ignore_ascii_case(b"html")
                && ws_skipped
                    .get(4)
                    .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>')
            {
                saw_html_doctype = true;
            }
            if let Some(after_doctype) = skip_doctype_declaration(slice) {
                slice = after_doctype;
                continue;
            }
        }
        break;
    }
    StrippedProlog {
        rest: slice,
        saw_xml_prolog,
        saw_html_doctype,
    }
}

/// Sniffs the MIME type of `bytes` using `infer` for binary magic signatures (100+ formats)
/// with a text-based HTML/SVG/XML script detection fallback.
///
/// Returns `None` for unrecognized or plain-text payloads without a distinctive
/// signature.
pub fn sniff_mime_type(bytes: &[u8]) -> Option<&'static str> {
    // 1. Binary magic-byte signatures via `infer` (covers PNG, JPEG, GIF, WebP, PDF, ZIP, GZIP,
    //    and 100+ additional binary formats).
    let mut infer_html_fallback = None;
    if let Some(kind) = infer::get(bytes) {
        let mime = kind.mime_type();
        // Why: `infer` classifies `<?xml` as `text/xml` and leading `<!--` comments as
        // `text/html` without inspecting what follows, which misclassifies commented SVGs
        // (`<!-- ... --><svg>`). Let the markup sniffer refine both (`RC-16`).
        if mime != "text/xml" && mime != "text/html" {
            return Some(mime);
        }
        if mime == "text/html" {
            infer_html_fallback = Some(mime);
        }
    }

    // 2. Text / markup / script signatures: decode optional UTF-16LE/BE BOM or strip UTF-8 BOM,
    //    then strip leading whitespace, HTML/XML comments (`<!-- ... -->`), processing
    //    instructions (`<?...?>`), and `<!DOCTYPE ...>` declarations BEFORE bounding to 8 KiB
    //    so padded prologs/DOCTYPE subsets or UTF-16 payloads cannot bypass detection (`RC-05`, `RC-16`, `P2-09`).
    let utf16_decoded = decode_utf16_bom(bytes);
    let after_bom: &[u8] = if let Some(ref decoded) = utf16_decoded {
        decoded.as_slice()
    } else {
        bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
    };

    let prolog = strip_leading_ws_and_prolog(after_bom);
    if prolog.rest.is_empty() {
        if prolog.saw_html_doctype {
            return Some("text/html");
        }
        if prolog.saw_xml_prolog {
            return Some("application/xml");
        }
        return infer_html_fallback;
    }

    let prefix_len = prolog.rest.len().min(TEXT_SNIFF_WINDOW_BYTES);
    let prefix = String::from_utf8_lossy(&prolog.rest[..prefix_len]);
    let lower = prefix.to_ascii_lowercase();

    let starts_with_tag = |s: &str, tag: &str| -> bool {
        s.strip_prefix(tag).is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
        })
    };

    if starts_with_tag(&lower, "<svg") {
        return Some("image/svg+xml");
    }
    if lower.starts_with("<!doctype html")
        || prolog.saw_html_doctype
        || starts_with_tag(&lower, "<html")
        || starts_with_tag(&lower, "<script")
        || starts_with_tag(&lower, "<head")
        || starts_with_tag(&lower, "<body")
        || starts_with_tag(&lower, "<iframe")
        || starts_with_tag(&lower, "<object")
        || starts_with_tag(&lower, "<embed")
        || starts_with_tag(&lower, "<style")
        // Why: `<img>` and `<a>` are script-capable HTML even without a
        // surrounding document (`onerror`, `javascript:` hrefs) (`S-SNIFF`).
        || starts_with_tag(&lower, "<img")
        || starts_with_tag(&lower, "<a")
    {
        return Some("text/html");
    }
    if prolog.saw_xml_prolog || lower.starts_with("<?xml") {
        if lower.contains("<svg") {
            return Some("image/svg+xml");
        }
        if lower.contains("<html") || lower.contains("<script") {
            return Some("text/html");
        }
        return Some("application/xml");
    }

    infer_html_fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_capable_fragments_without_a_document_are_html() {
        assert_eq!(
            sniff_mime_type(b"<img src=x onerror=alert(1)>"),
            Some("text/html")
        );
        assert_eq!(
            sniff_mime_type(b"<a href=\"javascript:alert(1)\">x</a>"),
            Some("text/html")
        );
        // A plain tag that merely starts with the same letters is not HTML.
        assert_eq!(sniff_mime_type(b"<abbr>not html"), None);
    }
}
