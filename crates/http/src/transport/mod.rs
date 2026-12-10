//! HTTP transport middleware: CORS, response compression, request body-size limits,
//! and the plain-HTTP connection acceptor.

pub mod body_limit;
pub mod compression;
pub mod cors;
pub mod server;

pub use body_limit::{BodyLimitConfig, BodyLimitLayer, DEFAULT_BODY_LIMIT_BYTES};
pub use compression::{
    CompressionConfig, CompressionLayer, CompressionPredicate, DEFAULT_COMPRESSION_MIN_SIZE_BYTES,
    SkipSensitiveHeaders,
};
pub use cors::{CorsAllowList, CorsConfig, CorsConfigError, CorsLayer};
pub use server::{DEFAULT_HEADER_READ_TIMEOUT, PlainServeConfig, serve_plain_listener};
