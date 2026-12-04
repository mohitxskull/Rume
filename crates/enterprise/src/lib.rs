//! Enterprise SAML/SCIM integrations and Saga workflow orchestration for Rume.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod enterprise;
#[cfg(feature = "saml")]
pub mod saml;
