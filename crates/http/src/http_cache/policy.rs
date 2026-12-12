//! Key policy for tenant-scoped HTTP caches.

use std::fmt;

/// Maximum namespace length accepted by [`TenantKeyPolicy::new`].
pub const MAX_TENANT_NAMESPACE_LEN: usize = 128;

/// Namespace that separates tenant-scoped cache keys from anonymous keys and
/// from other deployments sharing the same cache backend.
///
/// A tenant-scoped cache cannot be built without one: the policy is a
/// constructor argument of
/// [`HttpCacheLayer::tenant_scoped`](super::HttpCacheLayer::tenant_scoped),
/// not a builder default, so the tenant-agnostic combination is not
/// representable.
///
/// ```
/// use rume_http::http_cache::TenantKeyPolicy;
///
/// let policy = TenantKeyPolicy::new("billing-prod").expect("valid namespace");
/// assert_eq!(policy.namespace(), "billing-prod");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantKeyPolicy {
    namespace: String,
}

/// Error returned when a tenant key namespace is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantKeyPolicyError {
    /// The namespace was empty or only whitespace.
    Empty,
    /// The namespace exceeded [`MAX_TENANT_NAMESPACE_LEN`] bytes.
    TooLong {
        /// Actual length in bytes.
        len: usize,
        /// Maximum accepted length.
        max: usize,
    },
    /// The namespace contained a control character.
    ControlCharacter,
}

impl fmt::Display for TenantKeyPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("tenant key namespace must not be empty"),
            Self::TooLong { len, max } => write!(
                f,
                "tenant key namespace is {len} bytes, exceeding the {max}-byte limit"
            ),
            Self::ControlCharacter => {
                f.write_str("tenant key namespace must not contain control characters")
            }
        }
    }
}

impl std::error::Error for TenantKeyPolicyError {}

impl TenantKeyPolicy {
    /// Creates a policy that namespaces tenant keys under `namespace`.
    ///
    /// The namespace is trimmed; it must then be non-empty, at most
    /// [`MAX_TENANT_NAMESPACE_LEN`] bytes, and free of control characters.
    pub fn new(namespace: impl Into<String>) -> Result<Self, TenantKeyPolicyError> {
        let namespace = namespace.into();
        let namespace = namespace.trim();
        if namespace.is_empty() {
            return Err(TenantKeyPolicyError::Empty);
        }
        if namespace.len() > MAX_TENANT_NAMESPACE_LEN {
            return Err(TenantKeyPolicyError::TooLong {
                len: namespace.len(),
                max: MAX_TENANT_NAMESPACE_LEN,
            });
        }
        if namespace.chars().any(char::is_control) {
            return Err(TenantKeyPolicyError::ControlCharacter);
        }
        Ok(Self {
            namespace: namespace.to_string(),
        })
    }

    /// The namespace embedded in tenant-scoped cache keys.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_namespace() {
        assert_eq!(
            TenantKeyPolicy::new(" ").unwrap_err(),
            TenantKeyPolicyError::Empty
        );
        assert_eq!(
            TenantKeyPolicy::new("a".repeat(MAX_TENANT_NAMESPACE_LEN + 1)).unwrap_err(),
            TenantKeyPolicyError::TooLong {
                len: MAX_TENANT_NAMESPACE_LEN + 1,
                max: MAX_TENANT_NAMESPACE_LEN,
            }
        );
        assert_eq!(
            TenantKeyPolicy::new("a\nb").unwrap_err(),
            TenantKeyPolicyError::ControlCharacter
        );
        assert_eq!(
            TenantKeyPolicy::new("  acme  ").unwrap().namespace(),
            "acme"
        );
    }
}
