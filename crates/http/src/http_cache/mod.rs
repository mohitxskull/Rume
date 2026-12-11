//! HTTP response caching and conditional request middleware for Rume.

mod body;
mod cache_key;
mod conditional;
mod config;
pub(crate) mod directives;
pub(crate) mod etag;
mod headers;
mod layer;
mod policy;
mod response;
#[cfg(test)]
mod tenant_state_machine;
#[cfg(test)]
mod tests;

pub use conditional::{ConditionalRequestLayer, ConditionalRequestService};
pub use config::HttpCacheConfig;
pub use layer::{CacheScope, HttpCacheLayer, HttpCacheService};
pub use policy::{MAX_TENANT_NAMESPACE_LEN, TenantKeyPolicy, TenantKeyPolicyError};
