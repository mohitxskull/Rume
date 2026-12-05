//! Security hardening primitives: headers, CSRF protection, and structured audit logs.

pub mod audit;
pub mod csrf;
pub mod headers;

pub use audit::{AuditError, AuditLogger, AuditRecord, AuditStatus, SqlAuditLogger};
pub use csrf::{
    CsrfConfig, CsrfConfigError, CsrfLayer, CsrfService, MIN_CSRF_SECRET_LEN, SameSitePolicy,
};
pub use headers::{SecurityHeadersConfig, SecurityHeadersLayer, SecurityHeadersService};
