use sha2::{Digest, Sha256};

pub(super) fn compute_etag(body: &[u8], weak: bool) -> String {
    let digest = Sha256::digest(body);
    let hex_digest = hex::encode(digest);
    if weak {
        format!("W/\"{hex_digest}\"")
    } else {
        format!("\"{hex_digest}\"")
    }
}

/// Splits a comma-separated ETag list without splitting on commas inside double quotes.
fn split_etag_list(header_val: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;
    for (idx, ch) in header_val.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let slice = header_val[start..idx].trim();
                if !slice.is_empty() {
                    items.push(slice);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = header_val[start..].trim();
    if !tail.is_empty() {
        items.push(tail);
    }
    items
}

fn strip_single_weak_prefix(etag: &str) -> Option<&str> {
    let trimmed = etag.trim();
    let inner = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    // Must be a properly quoted entity-tag (`"..."`); rejects malformed `W/W/"x"`.
    if inner.len() >= 2 && inner.starts_with('"') && inner.ends_with('"') {
        Some(inner)
    } else {
        None
    }
}

pub(super) fn etag_matches_weak(header_val: &str, current_etag: &str) -> bool {
    let Some(current_norm) = strip_single_weak_prefix(current_etag) else {
        return false;
    };
    split_etag_list(header_val).into_iter().any(|candidate| {
        candidate == "*" || strip_single_weak_prefix(candidate) == Some(current_norm)
    })
}

pub(super) fn etag_matches_strong(header_val: &str, current_etag: &str) -> bool {
    // RFC 9110 13.1.1: `*` matches any current representation, weak ETag or not.
    if split_etag_list(header_val).into_iter().any(|c| c == "*") {
        return true;
    }
    let current = current_etag.trim();
    if current.starts_with("W/") || strip_single_weak_prefix(current).is_none() {
        return false;
    }
    split_etag_list(header_val)
        .into_iter()
        .any(|candidate| !candidate.starts_with("W/") && candidate == current)
}
