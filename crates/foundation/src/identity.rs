//! Transport-agnostic request identity shared by HTTP, gRPC and GraphQL.

use std::fmt;

/// Maximum accepted length of a tenant or user identifier.
const MAX_ID_LEN: usize = 128;

/// A validated tenant identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantId(String);

/// A validated user identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UserId(String);

/// Why an identifier was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    /// The identifier was empty or whitespace-only.
    Empty,
    /// The identifier exceeded the maximum accepted length.
    TooLong {
        /// Actual byte length.
        len: usize,
    },
    /// The identifier contained control characters.
    ControlCharacters,
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("identifier must not be empty"),
            Self::TooLong { len } => {
                write!(f, "identifier is {len} bytes; maximum is {MAX_ID_LEN}")
            }
            Self::ControlCharacters => {
                f.write_str("identifier must not contain control characters")
            }
        }
    }
}

impl std::error::Error for IdentityError {}

fn validate(raw: &str) -> Result<(), IdentityError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(IdentityError::Empty);
    }
    if raw.len() > MAX_ID_LEN {
        return Err(IdentityError::TooLong { len: raw.len() });
    }
    if raw.chars().any(char::is_control) {
        return Err(IdentityError::ControlCharacters);
    }
    Ok(())
}

impl TenantId {
    /// Validates and wraps `raw`.
    pub fn new(raw: impl Into<String>) -> Result<Self, IdentityError> {
        let raw = raw.into();
        validate(&raw)?;
        Ok(Self(raw.trim().to_string()))
    }

    /// Returns the identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl UserId {
    /// Validates and wraps `raw`.
    pub fn new(raw: impl Into<String>) -> Result<Self, IdentityError> {
        let raw = raw.into();
        validate(&raw)?;
        Ok(Self(raw.trim().to_string()))
    }

    /// Returns the identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The tenant and user resolved for one request.
///
/// Inserted into request extensions by the tenant/auth middleware and read by
/// transport-agnostic consumers (cache keys, rate limits, feature flags), so
/// they never depend on a specific Cargo feature to see tenant scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestIdentity {
    tenant: Option<TenantId>,
    user: Option<UserId>,
    user_tenant: Option<TenantId>,
}

impl RequestIdentity {
    /// Creates an empty identity.
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolved tenant, if any.
    pub fn tenant(&self) -> Option<&TenantId> {
        self.tenant.as_ref()
    }

    /// Resolved user, if any.
    pub fn user(&self) -> Option<&UserId> {
        self.user.as_ref()
    }

    /// Sets (or clears) the tenant.
    pub fn set_tenant(&mut self, tenant: Option<TenantId>) {
        self.tenant = tenant;
    }

    /// Sets (or clears) the user.
    pub fn set_user(&mut self, user: Option<UserId>) {
        self.user = user;
    }

    /// The tenant the authenticated user belongs to, when the auth layer knows it.
    pub fn user_tenant(&self) -> Option<&TenantId> {
        self.user_tenant.as_ref()
    }

    /// Sets (or clears) the authenticated user's tenant.
    pub fn set_user_tenant(&mut self, tenant: Option<TenantId>) {
        self.user_tenant = tenant;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_identifiers() {
        assert_eq!(TenantId::new("").unwrap_err(), IdentityError::Empty);
        assert_eq!(TenantId::new("  ").unwrap_err(), IdentityError::Empty);
        assert_eq!(
            TenantId::new("a".repeat(MAX_ID_LEN + 1)).unwrap_err(),
            IdentityError::TooLong {
                len: MAX_ID_LEN + 1
            }
        );
        assert_eq!(
            TenantId::new("a\nb").unwrap_err(),
            IdentityError::ControlCharacters
        );
        assert_eq!(TenantId::new(" acme ").unwrap().as_str(), "acme");
        assert_eq!(UserId::new("user-1").unwrap().as_str(), "user-1");
    }

    #[test]
    fn identity_accessors_roundtrip() {
        let mut identity = RequestIdentity::new();
        assert!(identity.tenant().is_none());
        identity.set_tenant(Some(TenantId::new("acme").unwrap()));
        identity.set_user(Some(UserId::new("u1").unwrap()));
        assert_eq!(identity.tenant().unwrap().as_str(), "acme");
        assert_eq!(identity.user().unwrap().as_str(), "u1");
        identity.set_tenant(None);
        assert!(identity.tenant().is_none());
        assert!(identity.user().is_some());
    }
}
