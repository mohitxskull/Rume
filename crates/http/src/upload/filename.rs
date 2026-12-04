/// Maximum sanitized filename byte length (POSIX/NTFS component limit).
pub(super) const MAX_FILENAME_BYTES: usize = 255;

fn is_windows_reserved_stem(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Sanitizes an untrusted client filename.
///
/// Strips directory prefixes (`/` and `\`), control characters, null bytes,
/// NTFS stream colons (`:`), and leading/trailing dots and whitespace, prefixes
/// Windows reserved device names (`CON`, `NUL`, etc.), caps length to 255 UTF-8
/// bytes, and falls back to `"upload.bin"` if the result is empty.
pub fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':'))
        .collect();

    let mut trimmed = cleaned.as_str();
    loop {
        let next = trimmed.trim().trim_matches('.');
        if next.len() == trimmed.len() {
            break;
        }
        trimmed = next;
    }

    if trimmed.is_empty() {
        return "upload.bin".to_string();
    }

    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    let mut out = if is_windows_reserved_stem(stem) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    if out.len() > MAX_FILENAME_BYTES {
        // Why: truncate ONLY the stem while preserving the trailing `.ext` so an attacker
        // cannot smuggle a disallowed extension (e.g. `a...a.png.html` -> `a...a.png`) past
        // `validate_extension` via 255-byte truncation (`P2-09`).
        out = if let Some((raw_stem, ext)) = out.rsplit_once('.')
            && !raw_stem.is_empty()
            && !ext.is_empty()
            && ext.len() + 1 < MAX_FILENAME_BYTES
        {
            let max_stem = MAX_FILENAME_BYTES - ext.len() - 1;
            let truncated_stem = truncate_utf8_bytes(raw_stem, max_stem)
                .trim_end_matches('.')
                .trim_end();
            let safe_stem = if truncated_stem.is_empty() {
                &"upload"[..max_stem.min("upload".len())]
            } else {
                truncated_stem
            };
            format!("{safe_stem}.{ext}")
        } else {
            truncate_utf8_bytes(&out, MAX_FILENAME_BYTES)
                .trim_end_matches('.')
                .trim_end()
                .to_string()
        };
        if out.is_empty() {
            return "upload.bin".to_string();
        }
    }

    out
}
