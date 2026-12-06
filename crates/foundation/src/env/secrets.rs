//! Secret detection and value redaction.
//!
//! Provides heuristics for detecting secret-valued environment keys and
//! redacting sensitive values for display, so secrets never leak into CLI
//! output, logs, or error responses.

/// Placeholder substituted for every redacted value.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Segments that always denote a credential.
const SENSITIVE_SEGMENTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "credential",
    "credentials",
    "authorization",
    "bearer",
    "jwt",
    "pem",
    "passphrase",
    "pass",
    "pwd",
    "cred",
    "key",
];

/// Segments that make a `*_URL` key credential-bearing.
const URL_SCHEME_SEGMENTS: &[&str] = &[
    "database",
    "db",
    "mysql",
    "postgres",
    "postgresql",
    "redis",
    "nats",
    "rabbitmq",
    "amqp",
    "mongo",
    "mongodb",
    "sql",
];

/// Splits a key into lowercase segments on `_`, `-`, `.`, and camelCase.
fn key_segments(key: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous: Option<char> = None;
    for ch in key.chars() {
        if matches!(ch, '_' | '-' | '.' | ' ' | '/') {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            previous = None;
            continue;
        }
        if ch.is_uppercase()
            && previous.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit())
            && !current.is_empty()
        {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
        previous = Some(ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Heuristic: is this key likely to hold a secret?
///
/// Segment-aware: `SESSION_TTL` is not secret, while `SESSION_ID`,
/// `SESSION_SECRET`, `client_secret`, `db_password`, `stripe_api_key`, `JWT_*`,
/// `*_PEM`, and credential-bearing `*_URL` keys are.
pub fn is_secret_key(key: &str) -> bool {
    let segments = key_segments(key);
    if segments.is_empty() {
        return false;
    }
    if segments
        .iter()
        .any(|s| SENSITIVE_SEGMENTS.contains(&s.as_str()))
    {
        return true;
    }
    let has = |needle: &str| segments.iter().any(|s| s == needle);
    if has("session") && (has("id") || has("cookie") || has("secret") || has("key")) {
        return true;
    }
    if has("url")
        && segments
            .iter()
            .any(|s| URL_SCHEME_SEGMENTS.contains(&s.as_str()))
    {
        return true;
    }
    // A bare `STRIPE_*` credential (e.g. `STRIPE_SK`) is still a secret.
    has("stripe") && segments.len() > 1
}

/// Heuristic: does this value look like a URL (or list of URLs) containing credentials?
pub fn value_looks_sensitive(value: &str) -> bool {
    // Why: scan every `://` occurrence (not just the first) so comma/whitespace-separated
    // multi-URL values detect credentials in non-first URLs, and stop authority scanning
    // at RFC 3986 authority delimiters (`/`, `?`, `#`) as well as `,` and whitespace so
    // query/fragment `@` characters (e.g. `?email=a@b.com`) are not mistaken for userinfo (`RC-19`).
    for rest in value.split("://").skip(1) {
        let end_authority = rest
            .find(|c: char| matches!(c, '/' | '?' | '#' | ',') || c.is_whitespace())
            .unwrap_or(rest.len());
        let authority = &rest[..end_authority];
        if let Some(at_pos) = authority.rfind('@')
            && !authority[..at_pos].is_empty()
        {
            return true;
        }
    }
    false
}

/// Redact a value for display when either the key or the value looks
/// sensitive.
///
/// Uses both key-based detection ([`is_secret_key`]) and value-based
/// detection ([`value_looks_sensitive`]), so a value like
/// `postgres://admin:password@localhost/db` is redacted even when the key
/// does not match the secret heuristics.
pub fn redact_value(key: &str, value: &str) -> String {
    if is_secret_key(key) || value_looks_sensitive(value) {
        REDACTED_PLACEHOLDER.to_string()
    } else {
        value.to_string()
    }
}

/// Redact credentials (passwords and bare token userinfo) from URLs found inside arbitrary text.
pub fn redact_credential_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(proto_pos) = rest.find("://") {
        let before = &rest[..proto_pos + 3];
        out.push_str(before);
        rest = &rest[proto_pos + 3..];

        // Find the boundary of the authority/URL per RFC 3986 (`/` / `?` / `#`) plus
        // common list/punctuation delimiters so `?email=a@b.com` is never corrupted (`RC-19`).
        let end_authority = rest
            .find(|c: char| {
                matches!(
                    c,
                    '/' | '?' | '#' | ',' | '"' | '\'' | '>' | '<' | ')' | ']' | '}'
                ) || c.is_whitespace()
            })
            .unwrap_or(rest.len());
        let authority = &rest[..end_authority];

        if let Some(at_pos) = authority.rfind('@') {
            let user_info = &authority[..at_pos];
            if !user_info.is_empty() {
                let host_and_rest = &authority[at_pos..];
                if let Some(colon_pos) = user_info.find(':') {
                    let user = &user_info[..colon_pos];
                    out.push_str(user);
                    out.push_str(":[REDACTED]");
                } else {
                    // Why: single-segment userinfo without `:` (e.g. `https://ghp_secret@github.com`)
                    // is commonly a bearer/API token and must be redacted as well (`RC-22`).
                    out.push_str(REDACTED_PLACEHOLDER);
                }
                out.push_str(host_and_rest);
                rest = &rest[end_authority..];
                continue;
            }
        }

        out.push_str(authority);
        rest = &rest[end_authority..];
    }

    out.push_str(rest);
    out
}

fn line_targets_secret_field(line: &str) -> bool {
    // 1. Check for `key "..."` in Figment error
    if let Some(pos) = line.find("key \"") {
        let start = pos + 5;
        if let Some(end) = line[start..].find('"') {
            let key_path = &line[start..start + end];
            if key_path.split('.').any(is_secret_key) {
                return true;
            }
        }
    }

    // 2. Check for `<field>: ...` at start of line
    if let Some(pos) = line.find(':') {
        let candidate = line[..pos].trim();
        if !candidate.is_empty()
            && !candidate.contains(' ')
            && candidate.split('.').any(is_secret_key)
        {
            return true;
        }
    }

    false
}

const QUOTED_SECRET_PREFIXES: &[&str] = &["string \"", "invalid value: \"", "found \""];

fn find_closing_quote(bytes: &[u8], start: usize) -> Option<usize> {
    // Why: Figment/serde debug formatting escapes embedded quotes as `\"`
    // and backslashes as `\\`, and multi-line values (such as PEM private keys)
    // contain raw newlines inside quotes. Scan across newlines while honoring escapes.
    let mut i = start;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn redact_secret_field_lines(text: &str) -> String {
    // Why: track quote state across newlines instead of splitting on `.lines()` first
    // so multi-line secrets (such as PEM private keys) inside quoted error payloads
    // are redacted completely rather than leaking lines 2..N (`RC-22`).
    let mut out = text.to_string();
    let mut line_start = 0usize;

    while line_start < out.len() {
        let line_end = out[line_start..]
            .find('\n')
            .map_or(out.len(), |rel| line_start + rel);

        if line_targets_secret_field(&out[line_start..line_end]) {
            let mut cursor = line_start;
            loop {
                let current_line_end = out[cursor..]
                    .find('\n')
                    .map_or(out.len(), |rel| cursor + rel);
                let line_slice = &out[cursor..current_line_end];

                // Find the earliest secret-value prefix on this logical line.
                let next_match = QUOTED_SECRET_PREFIXES
                    .iter()
                    .filter_map(|prefix| line_slice.find(prefix).map(|rel| (rel, *prefix)))
                    .min_by_key(|(rel, _)| *rel);

                let Some((rel, prefix)) = next_match else {
                    break;
                };

                let quote_content_start = cursor + rel + prefix.len();
                let closing = find_closing_quote(out.as_bytes(), quote_content_start);
                match closing {
                    Some(end) => {
                        out.replace_range(quote_content_start..end, REDACTED_PLACEHOLDER);
                        cursor = quote_content_start + REDACTED_PLACEHOLDER.len() + 1;
                    }
                    None => {
                        // Unclosed quote on a secret field line: redact through end of text.
                        out.replace_range(quote_content_start..out.len(), REDACTED_PLACEHOLDER);
                        return out;
                    }
                }
            }

            let next_nl = out[line_start..]
                .find('\n')
                .map_or(out.len(), |rel| line_start + rel);
            line_start = if next_nl < out.len() {
                next_nl + 1
            } else {
                out.len()
            };
        } else {
            line_start = if line_end < out.len() {
                line_end + 1
            } else {
                out.len()
            };
        }
    }

    out
}

/// Redact sensitive plaintext, secret key values, and credential URLs from
/// diagnostics, logs, and error messages.
pub fn redact_diagnostic_text(text: &str, known_secrets: &[&str]) -> String {
    let mut result = text.to_string();

    // 1. Redact all explicitly known secret values
    for secret in known_secrets {
        // Why: short values (a TTL of `1`, a port) would corrupt unrelated
        // tokens (`u16` -> `u[REDACTED]6`) without protecting anything.
        if secret.trim().len() >= 4 {
            result = result.replace(*secret, REDACTED_PLACEHOLDER);
        }
    }

    // 2. Redact credential URLs in text
    result = redact_credential_urls_in_text(&result);

    // 3. Redact secret-field error lines
    result = redact_secret_field_lines(&result);

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ttl_is_not_classified_as_secret() {
        assert!(!is_secret_key("SESSION_TTL"));
        assert!(!is_secret_key("TOKENIZER_MODEL"));
        assert!(is_secret_key("SESSION_ID"));
        assert!(is_secret_key("SESSION_SECRET"));
        assert!(is_secret_key("SESSION_COOKIE_SECRET"));
    }

    #[test]
    fn classifies_credential_keys_and_their_segments() {
        for key in [
            "client_secret",
            "db_password",
            "auth_token",
            "stripe_api_key",
            "APP_KEY",
            "DATABASE_URL",
            "MYSQL_URL",
            "REDIS_URL",
            "NATS_URL",
            "RABBITMQ_URL",
            "JWT_SIGNING",
            "TLS_PEM",
            "VAULT_PASSPHRASE",
            "APP_PASS",
            "DB_PWD",
            "APP_CRED",
            "AUTHORIZATION",
            "BEARER",
        ] {
            assert!(is_secret_key(key), "{key} must be secret");
        }
        assert!(!is_secret_key("BASE_URL"));
        assert!(!is_secret_key("HOST"));
    }

    #[test]
    fn diagnostic_redaction_preserves_u16() {
        let text = "failed to parse u16 from TTL=1";
        assert_eq!(
            redact_diagnostic_text(text, &["1"]),
            "failed to parse u16 from TTL=1"
        );
        assert!(
            redact_diagnostic_text("token=super-secret", &["super-secret"])
                .contains(REDACTED_PLACEHOLDER)
        );
    }

    #[test]
    fn redacts_secret_keys() {
        assert_eq!(redact_value("APP_KEY", "secret"), REDACTED_PLACEHOLDER);
        assert_eq!(redact_value("PASSWORD", "x"), REDACTED_PLACEHOLDER);
        assert_eq!(redact_value("API_TOKEN", "x"), REDACTED_PLACEHOLDER);
        assert_eq!(redact_value("HOST", "localhost"), "localhost");
    }

    #[test]
    fn redacts_credential_urls() {
        assert_eq!(
            redact_value("DATABASE_URL", "postgres://user:pass@host/db"),
            REDACTED_PLACEHOLDER
        );
        // Credential-bearing URL keys are always redacted, even without userinfo.
        assert_eq!(
            redact_value("DATABASE_URL", "postgres://host/db"),
            REDACTED_PLACEHOLDER
        );
    }

    #[test]
    fn detects_secret_keys() {
        assert!(is_secret_key("APP_KEY"));
        assert!(is_secret_key("API_TOKEN"));
        assert!(is_secret_key("DB_PASSWORD"));
        assert!(!is_secret_key("HOST"));
        assert!(!is_secret_key("PORT"));
    }

    #[test]
    fn redact_value_redacts_secret_keys() {
        // S-m1: broadened detection must catch keys the old heuristic missed.
        // These must be redacted, not printed as plaintext.
        assert_eq!(redact_value("APP_PASS", "s3cret"), REDACTED_PLACEHOLDER);
        assert_eq!(redact_value("DB_PWD", "s3cret"), REDACTED_PLACEHOLDER);
        assert_eq!(
            redact_value("STRIPE_SECRET_KEY", "sk_live_xxx"),
            REDACTED_PLACEHOLDER
        );
        assert_eq!(redact_value("APP_CRED", "s3cret"), REDACTED_PLACEHOLDER);
        assert_eq!(
            redact_value("MY_SECRET_VALUE", "s3cret"),
            REDACTED_PLACEHOLDER
        );
        assert_eq!(redact_value("ACCESS_TOKEN", "tok123"), REDACTED_PLACEHOLDER);
        // Non-secret keys must not be redacted.
        assert_eq!(redact_value("HOST", "localhost"), "localhost");
        assert_eq!(redact_value("PORT", "3000"), "3000");
    }

    #[test]
    fn redact_value_redacts_credential_urls_regardless_of_key() {
        // A value with user:pass@host is redacted even when the key is not a
        // secret key.
        assert_eq!(
            redact_value("DATABASE_URL", "postgres://admin:password@localhost/db"),
            REDACTED_PLACEHOLDER
        );
        assert_eq!(
            redact_value("ENDPOINT", "postgres://localhost/db"),
            "postgres://localhost/db"
        );
        assert_eq!(
            redact_value("NOT_A_SECRET_KEY", "postgres://admin:password@localhost/db"),
            REDACTED_PLACEHOLDER
        );
    }

    #[test]
    fn redact_diagnostic_text_redacts_known_secrets() {
        let msg = "failed to parse: token 'super_secret_xyz' is invalid";
        let redacted = redact_diagnostic_text(msg, &["super_secret_xyz"]);
        assert_eq!(redacted, "failed to parse: token '[REDACTED]' is invalid");
    }

    #[test]
    fn redact_diagnostic_text_redacts_credential_urls() {
        let msg = "error: cannot connect to postgres://admin:super_secret_pw@localhost:5432/mydb";
        let redacted = redact_diagnostic_text(msg, &[]);
        assert_eq!(
            redacted,
            "error: cannot connect to postgres://admin:[REDACTED]@localhost:5432/mydb"
        );
    }

    #[test]
    fn redact_diagnostic_text_redacts_secret_key_error_lines() {
        let msg = "api_key: invalid type: string \"super_secret_key_123\", expected u32";
        let redacted = redact_diagnostic_text(msg, &[]);
        assert_eq!(
            redacted,
            "api_key: invalid type: string \"[REDACTED]\", expected u32"
        );
    }

    #[test]
    fn redact_diagnostic_text_preserves_non_secret_errors() {
        let msg = "port: invalid type: string \"not_a_number\", expected u16";
        let redacted = redact_diagnostic_text(msg, &[]);
        assert_eq!(redacted, msg);
    }

    #[test]
    fn redact_diagnostic_text_handles_escaped_quotes_in_secret() {
        let msg = r#"api_key: invalid type: string "prefix\"leaked_tail", expected u32"#;
        let redacted = redact_diagnostic_text(msg, &[]);
        assert_eq!(
            redacted,
            "api_key: invalid type: string \"[REDACTED]\", expected u32"
        );
        assert!(!redacted.contains("leaked_tail"));
    }

    #[test]
    fn redact_diagnostic_text_redacts_multiline_pem_secret() {
        let msg = "private_key: invalid type: string \"-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC\n-----END PRIVATE KEY-----\", expected u32\nport: invalid type: string \"abc\", expected u16";
        let redacted = redact_diagnostic_text(msg, &[]);
        assert!(!redacted.contains("BEGIN PRIVATE KEY"));
        assert!(!redacted.contains("MIIEvQIBADAN"));
        assert!(!redacted.contains("END PRIVATE KEY"));
        assert!(
            redacted.contains("private_key: invalid type: string \"[REDACTED]\", expected u32")
        );
        assert!(redacted.contains("port: invalid type: string \"abc\", expected u16"));
    }

    #[test]
    fn redact_credential_urls_redacts_bare_userinfo_without_colon() {
        let url = "https://ghp_secret_token_123@github.com/org/repo.git";
        assert!(value_looks_sensitive(url));
        assert_eq!(redact_value("REPO_URL", url), REDACTED_PLACEHOLDER);
        let redacted = redact_credential_urls_in_text(&format!("clone failed: {url}"));
        assert_eq!(
            redacted,
            "clone failed: https://[REDACTED]@github.com/org/repo.git"
        );
        assert!(!redacted.contains("ghp_secret_token_123"));
    }

    #[test]
    fn value_looks_sensitive_detects_credentials_in_non_first_url() {
        let multi = "https://public.example.com,https://u:secret@priv.example.com";
        assert!(value_looks_sensitive(multi));
        assert_eq!(redact_value("ENDPOINTS", multi), REDACTED_PLACEHOLDER);
        assert_eq!(
            redact_credential_urls_in_text(multi),
            "https://public.example.com,https://u:[REDACTED]@priv.example.com"
        );
    }

    #[test]
    fn url_authority_scanning_stops_at_query_and_fragment_delimiters() {
        let query_email = "https://example.com?email=a@b.com";
        assert!(!value_looks_sensitive(query_email));
        assert_eq!(redact_credential_urls_in_text(query_email), query_email);

        let frag_email = "https://example.com#contact=a@b.com";
        assert!(!value_looks_sensitive(frag_email));
        assert_eq!(redact_credential_urls_in_text(frag_email), frag_email);
    }
}
