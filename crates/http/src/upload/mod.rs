//! Streaming multipart file upload extractor and validation.
//!
//! Note: Axum's `DefaultBodyLimit` defaults to 2 MiB and rejects larger
//! payloads before [`ValidatedMultipart`] runs. Routes accepting uploads larger
//! than 2 MiB should pair [`ValidatedMultipart`] with
//! `axum::extract::DefaultBodyLimit::disable()` (or `RequestBodyLimitLayer`).

mod extract;
mod filename;
mod sniff;
#[cfg(test)]
mod tests;
mod validate;

pub use self::extract::{ValidatedMultipart, extract_multipart_files};
pub use self::filename::sanitize_filename;
pub use self::sniff::sniff_mime_type;

const DEFAULT_MAX_FILE_SIZE_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_MAX_FILES: usize = 10;
const DEFAULT_MAX_TOTAL_BYTES: usize = 100 * 1024 * 1024;
const DEFAULT_MAX_FIELDS: usize = 64;

/// Configuration governing [`ValidatedMultipart`] and [`extract_multipart_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipartUploadConfig {
    /// Maximum bytes accepted per file.
    pub max_file_size_bytes: usize,
    /// Maximum number of files accepted per request.
    pub max_files: usize,
    /// Maximum cumulative bytes accepted across all multipart fields (file and non-file).
    pub max_total_bytes: usize,
    /// Maximum number of multipart fields (both file and non-file) accepted per request.
    pub max_fields: usize,
    /// Allowed MIME types; empty accepts any.
    pub allowed_mime_types: Vec<String>,
    /// Allowed file extensions; empty accepts any.
    pub allowed_extensions: Vec<String>,
}

impl Default for MultipartUploadConfig {
    fn default() -> Self {
        Self {
            max_file_size_bytes: DEFAULT_MAX_FILE_SIZE_BYTES,
            max_files: DEFAULT_MAX_FILES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_fields: DEFAULT_MAX_FIELDS,
            allowed_mime_types: Vec::new(),
            allowed_extensions: Vec::new(),
        }
    }
}

/// A validated uploaded file extracted from a multipart request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFile {
    /// Multipart field name.
    pub field_name: String,
    /// Original client-supplied file name.
    pub file_name: String,
    /// File name sanitized for safe storage.
    pub sanitized_file_name: String,
    /// Declared content type, when present.
    pub content_type: Option<String>,
    /// File contents.
    pub bytes: Vec<u8>,
}
