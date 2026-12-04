use super::error::ScimStoreError;

/// Evaluates an RFC 9110 / RFC 7644 `If-Match` header value (possibly comma-folded from
/// multiple header lines) against a resource's current ETag using quote-aware splitting
/// so commas inside quoted entity tags (e.g. `"v1,2"`) are preserved intact (`P2-08`).
pub fn if_match_satisfies(if_match: &str, current_etag: Option<&str>) -> bool {
    let mut candidates: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let bytes = if_match.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let token = if_match[start..idx].trim();
                if !token.is_empty() {
                    candidates.push(token);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return false;
    }
    let tail = if_match[start..].trim();
    if !tail.is_empty() {
        candidates.push(tail);
    }
    if candidates.is_empty() {
        return false;
    }

    let Some(current) = current_etag else {
        return candidates.contains(&"*");
    };
    let current_norm = current.trim().strip_prefix("W/").unwrap_or(current.trim());
    candidates.into_iter().any(|candidate| {
        if candidate == "*" {
            return true;
        }
        let cand_norm = candidate.strip_prefix("W/").unwrap_or(candidate);
        cand_norm == current_norm
    })
}

pub(super) fn check_expected_version(
    expected_version: Option<&str>,
    current_version: Option<&str>,
) -> Result<(), ScimStoreError> {
    if let Some(expected) = expected_version
        && !if_match_satisfies(expected, current_version)
    {
        return Err(ScimStoreError::PreconditionFailed {
            detail: "resource version does not match If-Match precondition".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_match_satisfies_handles_quoted_commas_and_folded_lists() {
        // Comma inside quoted ETag must NOT split the entity tag.
        assert!(if_match_satisfies("\"v1,2\"", Some("\"v1,2\"")));
        assert!(!if_match_satisfies("\"v1,2\"", Some("\"v1\"")));
        assert!(!if_match_satisfies("\"v1,2\"", Some("\"2\"")));
        // Folded list with multiple ETags and weak prefix.
        assert!(if_match_satisfies(
            "\"other\", W/\"v1,2\", \"third\"",
            Some("\"v1,2\"")
        ));
        assert!(if_match_satisfies("*", Some("W/\"v1\"")));
        assert!(!if_match_satisfies("\"unclosed", Some("\"unclosed")));
    }
}
