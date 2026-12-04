use axum::extract::{FromRequest, Multipart, Request};
use axum::http::StatusCode;
use rume_foundation::AppError;

use super::filename::sanitize_filename;
use super::validate::{validate_extension, validate_mime_type, validate_sniffed_mime_type};
use super::{MultipartUploadConfig, UploadedFile};

/// Axum [`FromRequest`] extractor that streams and validates multipart file uploads.
///
/// Reads an optional [`MultipartUploadConfig`] from request extensions, falling
/// back to [`MultipartUploadConfig::default()`].
#[derive(Debug, Clone)]
pub struct ValidatedMultipart {
    /// Validated uploaded files.
    pub files: Vec<UploadedFile>,
}

impl<S> FromRequest<S> for ValidatedMultipart
where
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let config = req
            .extensions()
            .get::<MultipartUploadConfig>()
            .cloned()
            .unwrap_or_default();

        let multipart =
            Multipart::from_request(req, state)
                .await
                .map_err(|e| AppError::BadRequest {
                    code: "INVALID_MULTIPART",
                    message: format!("invalid multipart request: {e}"),
                })?;

        let files = extract_multipart_files(multipart, &config).await?;
        Ok(Self { files })
    }
}

/// Streams and validates multipart file fields according to `config`.
pub async fn extract_multipart_files(
    mut multipart: Multipart,
    config: &MultipartUploadConfig,
) -> Result<Vec<UploadedFile>, AppError> {
    let mut files = Vec::new();
    let mut total_fields: usize = 0;
    let mut total_bytes: usize = 0;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest {
            code: "INVALID_MULTIPART",
            message: format!("failed to read multipart field: {e}"),
        })?
    {
        // Why: bound both field count and total bytes across ALL fields (file and non-file)
        // so an attacker cannot exhaust CPU/RAM with unbounded non-file form fields.
        total_fields = total_fields.saturating_add(1);
        if total_fields > config.max_fields {
            return Err(AppError::BadRequest {
                code: "TOO_MANY_FIELDS",
                message: format!("maximum of {} multipart fields exceeded", config.max_fields),
            });
        }

        let Some(raw_file_name) = field.file_name().map(ToString::to_string) else {
            while let Some(chunk) = field.chunk().await.map_err(|e| AppError::BadRequest {
                code: "INVALID_MULTIPART",
                message: format!("failed to read multipart chunk: {e}"),
            })? {
                if total_bytes.saturating_add(chunk.len()) > config.max_total_bytes {
                    return Err(AppError::Public {
                        status: StatusCode::PAYLOAD_TOO_LARGE,
                        code: "PAYLOAD_TOO_LARGE",
                        message: format!(
                            "multipart payload exceeds maximum total size of {} bytes",
                            config.max_total_bytes
                        ),
                    });
                }
                total_bytes = total_bytes.saturating_add(chunk.len());
            }
            continue;
        };

        if files.len() >= config.max_files {
            return Err(AppError::BadRequest {
                code: "TOO_MANY_FILES",
                message: format!("maximum of {} uploaded files exceeded", config.max_files),
            });
        }

        let field_name = field.name().unwrap_or("file").to_string();
        let content_type = field.content_type().map(ToString::to_string);
        let sanitized_file_name = sanitize_filename(&raw_file_name);

        validate_mime_type(content_type.as_deref(), &config.allowed_mime_types)?;
        validate_extension(&sanitized_file_name, &config.allowed_extensions)?;

        let mut bytes = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|e| AppError::BadRequest {
            code: "INVALID_MULTIPART",
            message: format!("failed to read multipart chunk: {e}"),
        })? {
            if bytes.len().saturating_add(chunk.len()) > config.max_file_size_bytes {
                return Err(AppError::Public {
                    status: StatusCode::PAYLOAD_TOO_LARGE,
                    code: "PAYLOAD_TOO_LARGE",
                    message: format!(
                        "uploaded file exceeds maximum size of {} bytes",
                        config.max_file_size_bytes
                    ),
                });
            }
            if total_bytes.saturating_add(chunk.len()) > config.max_total_bytes {
                return Err(AppError::Public {
                    status: StatusCode::PAYLOAD_TOO_LARGE,
                    code: "PAYLOAD_TOO_LARGE",
                    message: format!(
                        "multipart payload exceeds maximum total size of {} bytes",
                        config.max_total_bytes
                    ),
                });
            }
            total_bytes = total_bytes.saturating_add(chunk.len());
            bytes.extend_from_slice(&chunk);
        }

        validate_sniffed_mime_type(
            &bytes,
            content_type.as_deref(),
            &sanitized_file_name,
            &config.allowed_mime_types,
            &config.allowed_extensions,
        )?;

        files.push(UploadedFile {
            field_name,
            file_name: raw_file_name,
            sanitized_file_name,
            content_type,
            bytes,
        });
    }

    Ok(files)
}
