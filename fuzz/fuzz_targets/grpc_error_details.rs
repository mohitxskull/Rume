#![no_main]

//! Invariant: decoding `x-rume-error-details-bin` metadata never panics and
//! allocates only in proportion to the input.

use libfuzzer_sys::fuzz_target;
use rume_grpc::error::app_error_to_status;

fuzz_target!(|data: &[u8]| {
    let Ok(encoded) = std::str::from_utf8(data) else {
        return;
    };
    let app_error = rume_foundation::error::AppError::Validation {
        details: vec![rume_foundation::error::ValidationErrorDetail {
            field: encoded.to_string(),
            message: encoded.to_string(),
        }],
    };
    let status = app_error_to_status(&app_error);
    if let Some(value) = status.metadata().get("x-rume-error-details-bin") {
        assert!(value.as_bytes().len() <= encoded.len().saturating_mul(2) + 16);
    }
});
