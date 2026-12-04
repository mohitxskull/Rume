use super::filename::MAX_FILENAME_BYTES;
use super::validate::validate_extension;
use super::*;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::{Extension, Json, Router};
use tower::ServiceExt;

#[test]
fn sanitize_filename_strips_traversal_and_control_chars() {
    assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_filename(r"..\..\secret.txt"), "secret.txt");
    assert_eq!(sanitize_filename(".hidden"), "hidden");
    assert_eq!(sanitize_filename(".."), "upload.bin");
    assert_eq!(sanitize_filename(". .."), "upload.bin");
    assert_eq!(sanitize_filename(""), "upload.bin");
    assert_eq!(sanitize_filename("a\x00b\nc.txt"), "abc.txt");
    assert_eq!(
        sanitize_filename("file.txt:zone.identifier"),
        "file.txtzone.identifier"
    );
    assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
    assert_eq!(sanitize_filename("nul"), "_nul");
    assert_eq!(sanitize_filename("LPT1.log"), "_LPT1.log");
    let long = "a".repeat(400);
    assert_eq!(sanitize_filename(&long).len(), 255);
}

fn build_multipart_body(
    boundary: &str,
    name: &str,
    filename: &str,
    content_type: &str,
    data: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[tokio::test]
async fn multipart_extractor_enforces_size_mime_and_extension_limits() {
    let config = MultipartUploadConfig {
        max_file_size_bytes: 16,
        max_files: 2,
        allowed_mime_types: vec!["text/plain".to_string()],
        allowed_extensions: vec!["txt".to_string()],
        ..Default::default()
    };

    let app = Router::new()
            .route(
                "/upload",
                post(|ValidatedMultipart { files }| async move {
                    Json(serde_json::json!({ "count": files.len(), "name": files[0].sanitized_file_name }))
                }),
            )
            .layer(Extension(config));

    let boundary = "----rume-test-boundary";

    // Valid upload
    let valid_body = build_multipart_body(boundary, "file", "../hello.txt", "text/plain", b"hello");
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(valid_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Oversized upload -> 413
    let big_body = build_multipart_body(boundary, "file", "big.txt", "text/plain", &[b'x'; 32]);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(big_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Disallowed MIME -> 415
    let bad_mime_body = build_multipart_body(
        boundary,
        "file",
        "doc.txt",
        "application/octet-stream",
        b"hi",
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(bad_mime_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Disallowed extension -> 400 or 415
    let bad_ext_body = build_multipart_body(boundary, "file", "script.exe", "text/plain", b"hi");
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(bad_ext_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::BAD_REQUEST
            || resp.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}

#[tokio::test]
async fn multipart_extractor_accepts_large_upload_with_default_body_limit_disabled() {
    let config = MultipartUploadConfig {
        max_file_size_bytes: 3 * 1024 * 1024,
        max_files: 1,
        allowed_mime_types: vec![],
        allowed_extensions: vec![],
        ..Default::default()
    };

    let app = Router::new()
        .route(
            "/upload-large",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "size": files[0].bytes.len() }))
            }),
        )
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(Extension(config));

    let boundary = "----rume-large-boundary";
    let payload = vec![b'a'; 2_500_000];
    let body = build_multipart_body(
        boundary,
        "file",
        "large.bin",
        "application/octet-stream",
        &payload,
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload-large")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn multipart_extractor_enforces_max_fields_and_max_total_bytes_on_non_file_fields() {
    let config = MultipartUploadConfig {
        max_file_size_bytes: 64,
        max_files: 4,
        max_total_bytes: 32,
        max_fields: 3,
        allowed_mime_types: vec![],
        allowed_extensions: vec![],
    };

    let app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(config));

    let boundary = "----rume-bounds-boundary";

    // 4 non-file fields exceeds max_fields = 3 -> 400 Bad Request
    let mut too_many_fields = Vec::new();
    for i in 0..4 {
        too_many_fields.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"f{i}\"\r\n\r\nhi\r\n")
                .as_bytes(),
        );
    }
    too_many_fields.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(too_many_fields))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Single non-file field of 40 bytes exceeds max_total_bytes = 32 -> 413
    let mut oversized_non_file = Vec::new();
    oversized_non_file.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\n").as_bytes(),
    );
    oversized_non_file.extend_from_slice(&[b'x'; 40]);
    oversized_non_file.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(oversized_non_file))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn multipart_extractor_rejects_html_payload_disguised_as_image_png() {
    let config = MultipartUploadConfig {
        max_file_size_bytes: 1024,
        max_files: 1,
        allowed_mime_types: vec!["image/png".to_string()],
        allowed_extensions: vec!["png".to_string()],
        ..Default::default()
    };

    let app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(config));

    let boundary = "----rume-sniff-boundary";

    // HTML/script payload pretending to be image/png -> 415 Unsupported Media Type
    let spoofed_body = build_multipart_body(
        boundary,
        "file",
        "evil.png",
        "image/png",
        b"<html><script>alert(1)</script></html>",
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(spoofed_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Genuine PNG magic header -> 200 OK
    let valid_png = build_multipart_body(
        boundary,
        "file",
        "ok.png",
        "image/png",
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
    );
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(valid_png))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn multipart_sniffing_rejects_invalid_utf8_and_padded_html_and_accepts_text_xml() {
    let img_config = MultipartUploadConfig {
        max_file_size_bytes: 4096,
        max_files: 1,
        allowed_mime_types: vec!["image/png".to_string()],
        allowed_extensions: vec!["png".to_string()],
        ..Default::default()
    };

    let img_app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(img_config));

    let boundary = "----rume-rc05-boundary";

    // 1. HTML script with invalid UTF-8 trailing byte `\xff` pretending to be image/png -> 415
    let invalid_utf8_xss = build_multipart_body(
        boundary,
        "file",
        "evil.png",
        "image/png",
        b"<script>alert(1)</script>\xff",
    );
    let resp = img_app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(invalid_utf8_xss))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 2. >=512 leading spaces before `<html><body>xss</body></html>` -> 415
    let mut padded_html = vec![b' '; 512];
    padded_html.extend_from_slice(b"<html><body>xss</body></html>");
    let padded_body =
        build_multipart_body(boundary, "file", "padded.png", "image/png", &padded_html);
    let resp = img_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(padded_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 3. Legitimate XML uploaded as `text/xml` when `text/xml` is allowed -> 200 OK
    let xml_config = MultipartUploadConfig {
        max_file_size_bytes: 4096,
        max_files: 1,
        allowed_mime_types: vec!["text/xml".to_string()],
        allowed_extensions: vec!["xml".to_string()],
        ..Default::default()
    };
    let xml_app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(xml_config));
    let xml_body = build_multipart_body(
        boundary,
        "file",
        "feed.xml",
        "text/xml",
        b"<?xml version=\"1.0\"?><root/>",
    );
    let resp = xml_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(xml_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 4. Form-feed (`\x0c`) leading whitespace before `<script>` pretending to be image/png -> 415
    let ff_config = MultipartUploadConfig {
        max_file_size_bytes: 4096,
        max_files: 1,
        allowed_mime_types: vec!["image/png".to_string()],
        allowed_extensions: vec!["png".to_string()],
        ..Default::default()
    };
    let ff_app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(ff_config));
    let ff_body = build_multipart_body(
        boundary,
        "file",
        "ff.png",
        "image/png",
        b"\x0c<script>alert(1)</script>",
    );
    let resp = ff_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(ff_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 5. Genuine WAV uploaded with `audio/wav` when `infer` returns `audio/x-wav` -> 200 OK
    let wav_config = MultipartUploadConfig {
        max_file_size_bytes: 4096,
        max_files: 1,
        allowed_mime_types: vec!["audio/wav".to_string()],
        allowed_extensions: vec!["wav".to_string()],
        ..Default::default()
    };
    let wav_app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(wav_config));
    let wav_body = build_multipart_body(
        boundary,
        "file",
        "clip.wav",
        "audio/wav",
        b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00",
    );
    let resp = wav_app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(wav_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn allowed_extensions_only_cross_checks_sniffed_mime_and_long_comment_svg() {
    // 1. >512B comment before `<svg>` must still be detected as `image/svg+xml` (not `application/xml`)
    let long_comment = format!("<!-- {} -->", "x".repeat(1024));
    let svg_after_comment = format!("{long_comment}<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    assert_eq!(
        sniff_mime_type(svg_after_comment.as_bytes()),
        Some("image/svg+xml")
    );

    let xml_then_long_comment_svg =
        format!("<?xml version=\"1.0\"?>{long_comment}<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    assert_eq!(
        sniff_mime_type(xml_then_long_comment_svg.as_bytes()),
        Some("image/svg+xml")
    );

    // 2. `allowed_extensions: ["png"]` with empty `allowed_mime_types` rejects HTML and plain text
    let ext_only_config = MultipartUploadConfig {
        max_file_size_bytes: 4096,
        max_files: 1,
        allowed_mime_types: vec![],
        allowed_extensions: vec!["png".to_string()],
        ..Default::default()
    };
    let app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(ext_only_config));
    let boundary = "----rume-rc16-boundary";

    let html_as_png = build_multipart_body(
        boundary,
        "file",
        "avatar.png",
        "text/html",
        b"<html><script>alert(1)</script></html>",
    );
    let resp_html = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(html_as_png))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_html.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let text_as_png = build_multipart_body(
        boundary,
        "file",
        "avatar.png",
        "text/plain",
        b"definitely not a png",
    );
    let resp_text = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(text_as_png))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_text.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Genuine PNG still succeeds
    let ok_png = build_multipart_body(
        boundary,
        "file",
        "avatar.png",
        "image/png",
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
    );
    let resp_ok = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(ok_png))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn p2_09_upload_hardening_preserves_ext_blocks_text_smuggling_and_sniffs_doctype_utf16_svg() {
    // 1. 255-byte truncation must preserve the real trailing extension (`.html`), not mutate it into `.png`.
    let crafted = format!("{}.png.html", "a".repeat(251));
    let sanitized = sanitize_filename(&crafted);
    assert!(sanitized.len() <= MAX_FILENAME_BYTES);
    assert!(
        sanitized.ends_with(".html"),
        "truncation must preserve `.html` extension, got '{sanitized}'"
    );
    assert!(
        validate_extension(&sanitized, &["png".to_string()]).is_err(),
        "truncated `.png.html` must still be rejected when only `png` is allowed"
    );

    // 2. `allowed_extensions: ["txt"]` with empty `allowed_mime_types` rejects binary/PDF/ELF smuggling.
    let txt_config = MultipartUploadConfig {
        max_file_size_bytes: 4096,
        max_files: 1,
        allowed_mime_types: vec![],
        allowed_extensions: vec!["txt".to_string()],
        ..Default::default()
    };
    let app = Router::new()
        .route(
            "/upload",
            post(|ValidatedMultipart { files }| async move {
                Json(serde_json::json!({ "count": files.len() }))
            }),
        )
        .layer(Extension(txt_config));
    let boundary = "----rume-p209-boundary";

    // PDF smuggled as notes.txt -> 415
    let pdf_as_txt = build_multipart_body(
        boundary,
        "file",
        "notes.txt",
        "text/plain",
        b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n",
    );
    let resp_pdf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(pdf_as_txt))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_pdf.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // ELF binary smuggled as notes.txt -> 415
    let mut elf = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    elf.resize(64, 0);
    let elf_as_txt = build_multipart_body(boundary, "file", "notes.txt", "text/plain", &elf);
    let resp_elf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(elf_as_txt))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_elf.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Genuine plain text still succeeds -> 200 OK
    let ok_txt = build_multipart_body(
        boundary,
        "file",
        "notes.txt",
        "text/plain",
        b"plain text notes",
    );
    let resp_ok = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(ok_txt))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);

    // 3. `<!DOCTYPE svg [<!-- 9000 bytes -->]><svg/>` and UTF-16LE/BE BOM SVGs are detected.
    let padded_doctype_svg = format!(
        "<?xml version=\"1.0\"?><!DOCTYPE svg [<!-- {} -->]><svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        "x".repeat(9000)
    );
    assert_eq!(
        sniff_mime_type(padded_doctype_svg.as_bytes()),
        Some("image/svg+xml")
    );

    let mut utf16le_svg = vec![0xFF, 0xFE];
    for unit in "<svg xmlns=\"http://www.w3.org/2000/svg\"/>".encode_utf16() {
        utf16le_svg.extend_from_slice(&unit.to_le_bytes());
    }
    assert_eq!(sniff_mime_type(&utf16le_svg), Some("image/svg+xml"));

    let mut utf16be_html = vec![0xFE, 0xFF];
    for unit in "<script>alert(1)</script>".encode_utf16() {
        utf16be_html.extend_from_slice(&unit.to_be_bytes());
    }
    assert_eq!(sniff_mime_type(&utf16be_html), Some("text/html"));

    // 4. `P3-05`: multi-byte leading UTF-8 stem fallback never exceeds MAX_FILENAME_BYTES.
    let multibyte_overlong = format!("é.{}", "a".repeat(253));
    let sanitized_mb = sanitize_filename(&multibyte_overlong);
    assert!(
        sanitized_mb.len() <= MAX_FILENAME_BYTES,
        "sanitized filename exceeded 255 bytes: len={}",
        sanitized_mb.len()
    );
}
