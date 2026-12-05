//! Authentication, authorization, security hardening, and multi-tenancy primitives for Rume.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod auth;
pub mod flags;
pub mod metering;
pub mod security;
pub mod sql;
pub mod tenant;

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz_support;
