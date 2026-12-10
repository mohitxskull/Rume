//! Enterprise SAML 2.0 and SCIM 2.0 integrations for Rume.
//!
//! Saga orchestration lives in `rume-workflow`, not here.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod enterprise;
#[cfg(feature = "saml")]
pub mod saml;
