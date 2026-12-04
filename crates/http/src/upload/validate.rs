use std::path::Path;

use axum::http::StatusCode;
use rume_foundation::AppError;

use super::sniff::sniff_mime_type;

fn requires_magic_signature(mime: &str) -> bool {
    matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/tiff"
            | "image/avif"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
            | "application/pdf"
            | "application/zip"
            | "application/gzip"
            | "application/x-tar"
            | "application/x-rar-compressed"
            | "application/vnd.rar"
            | "application/x-7z-compressed"
            | "application/x-bzip2"
            | "application/x-xz"
            | "application/zstd"
            | "application/wasm"
            | "video/mp4"
            | "video/webm"
            | "video/x-matroska"
            | "video/quicktime"
            | "video/x-msvideo"
            | "audio/mpeg"
            | "audio/ogg"
            | "audio/wav"
            | "audio/x-wav"
            | "audio/flac"
            | "audio/x-flac"
            | "audio/aac"
            | "font/woff"
            | "font/woff2"
            | "font/ttf"
            | "font/otf"
    ) || mime.starts_with("application/vnd.openxmlformats-officedocument.")
}

fn mime_types_equivalent(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    matches!(
        (
            a.to_ascii_lowercase().as_str(),
            b.to_ascii_lowercase().as_str()
        ),
        ("text/xml", "application/xml")
            | ("application/xml", "text/xml")
            | ("image/x-icon", "image/vnd.microsoft.icon")
            | ("image/vnd.microsoft.icon", "image/x-icon")
            | ("audio/wav", "audio/x-wav")
            | ("audio/x-wav", "audio/wav")
            | ("audio/flac", "audio/x-flac")
            | ("audio/x-flac", "audio/flac")
            | ("application/x-rar-compressed", "application/vnd.rar")
            | ("application/vnd.rar", "application/x-rar-compressed")
    )
}

fn expected_mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "avif" => Some("image/avif"),
        "ico" => Some("image/x-icon"),
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        "zip" => Some("application/zip"),
        "gz" | "gzip" => Some("application/gzip"),
        "tar" => Some("application/x-tar"),
        "rar" => Some("application/x-rar-compressed"),
        "7z" => Some("application/x-7z-compressed"),
        "bz2" => Some("application/x-bzip2"),
        "xz" => Some("application/x-xz"),
        "zst" => Some("application/zstd"),
        "wasm" => Some("application/wasm"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mkv" => Some("video/x-matroska"),
        "mov" => Some("video/quicktime"),
        "avi" => Some("video/x-msvideo"),
        "mp3" => Some("audio/mpeg"),
        "ogg" => Some("audio/ogg"),
        "wav" => Some("audio/wav"),
        "flac" => Some("audio/flac"),
        "aac" => Some("audio/aac"),
        "woff" => Some("font/woff"),
        "woff2" => Some("font/woff2"),
        "ttf" => Some("font/ttf"),
        "otf" => Some("font/otf"),
        "xml" => Some("application/xml"),
        "html" | "htm" => Some("text/html"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        _ => None,
    }
}

pub(super) fn validate_sniffed_mime_type(
    bytes: &[u8],
    content_type: Option<&str>,
    file_name: &str,
    allowed_mime_types: &[String],
    allowed_extensions: &[String],
) -> Result<(), AppError> {
    if allowed_mime_types.is_empty() && allowed_extensions.is_empty() {
        return Ok(());
    }

    let declared = content_type
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase());
    let sniffed = sniff_mime_type(bytes);

    // Why: client-supplied `Content-Type` headers are untrusted; sniff magic bytes
    // and markup signatures so HTML/script payloads disguised as `image/png` (or
    // binary mismatches) are rejected with 415 Unsupported Media Type (`RC-16`, `RC-05`).
    if !allowed_mime_types.is_empty() {
        match sniffed {
            Some(detected) => {
                let detected_allowed = allowed_mime_types
                    .iter()
                    .any(|a| mime_types_equivalent(a, detected));
                let matches_declared = declared
                    .as_deref()
                    .is_none_or(|d| mime_types_equivalent(d, detected));
                if !detected_allowed || !matches_declared {
                    return Err(AppError::Public {
                        status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        code: "UNSUPPORTED_MEDIA_TYPE",
                        message: format!(
                            "uploaded file content (detected {detected}) does not match allowed MIME types"
                        ),
                    });
                }
            }
            None => {
                if let Some(ref d) = declared
                    && requires_magic_signature(d)
                {
                    return Err(AppError::Public {
                        status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        code: "UNSUPPORTED_MEDIA_TYPE",
                        message: format!(
                            "uploaded file content does not match declared MIME type {d}"
                        ),
                    });
                }
            }
        }
    }

    // Why: configurations that restrict only `allowed_extensions` (leaving `allowed_mime_types`
    // empty) must still cross-check sniffed content against the file extension so HTML or
    // plain text uploaded as `avatar.png` is rejected (`RC-16`).
    if !allowed_extensions.is_empty() {
        let ext = Path::new(file_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let expected_mime = ext.as_deref().and_then(expected_mime_for_extension);

        match (expected_mime, sniffed) {
            (Some(expected), Some(detected)) if !mime_types_equivalent(expected, detected) => {
                return Err(AppError::Public {
                    status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    code: "UNSUPPORTED_MEDIA_TYPE",
                    message: format!(
                        "uploaded file content (detected {detected}) does not match file extension"
                    ),
                });
            }
            (Some(expected), None) if requires_magic_signature(expected) => {
                return Err(AppError::Public {
                    status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    code: "UNSUPPORTED_MEDIA_TYPE",
                    message: format!(
                        "uploaded file content does not match expected MIME type {expected} for extension"
                    ),
                });
            }
            // Why: unmapped/text extensions (`txt`, `csv`, `json`, `md`, etc.) have no
            // magic-byte mapping in `expected_mime_for_extension`; detecting ANY binary or
            // markup signature (ELF, PE, PDF, ZIP, HTML, SVG, XML, etc.) means the payload
            // is being smuggled under a text extension (`P2-09`).
            (None, Some(detected)) => {
                return Err(AppError::Public {
                    status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    code: "UNSUPPORTED_MEDIA_TYPE",
                    message: format!(
                        "uploaded file content (detected {detected}) does not match file extension"
                    ),
                });
            }
            _ => {}
        }
    }

    Ok(())
}

pub(super) fn validate_mime_type(
    content_type: Option<&str>,
    allowed_mime_types: &[String],
) -> Result<(), AppError> {
    if allowed_mime_types.is_empty() {
        return Ok(());
    }

    let essence = content_type
        .and_then(|ct| ct.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase());

    let allowed = essence
        .as_deref()
        .is_some_and(|e| allowed_mime_types.iter().any(|a| a.eq_ignore_ascii_case(e)));

    if !allowed {
        return Err(AppError::Public {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            code: "UNSUPPORTED_MEDIA_TYPE",
            message: "uploaded file MIME type is not allowed".to_string(),
        });
    }

    Ok(())
}

pub(super) fn validate_extension(
    file_name: &str,
    allowed_extensions: &[String],
) -> Result<(), AppError> {
    if allowed_extensions.is_empty() {
        return Ok(());
    }

    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());

    let allowed = ext.as_deref().is_some_and(|e| {
        allowed_extensions
            .iter()
            .any(|a| a.trim_start_matches('.').eq_ignore_ascii_case(e))
    });

    if !allowed {
        return Err(AppError::BadRequest {
            code: "UNSUPPORTED_FILE_EXTENSION",
            message: "uploaded file extension is not allowed".to_string(),
        });
    }

    Ok(())
}
