//! Lease tokens presented when acknowledging or renewing claimed work.

use std::fmt;

use zeroize::Zeroizing;

/// A lease token minted when a worker claims a job, outbox message or run.
///
/// The type makes the token mandatory at every ack/renew boundary: a store
/// cannot accept a bare string, so an adapter that forgets the
/// `AND lease_token = ?` predicate is a compile-time omission rather than a
/// silent stale-completion bug.
///
/// Stores mint a token when they claim a row; `Debug` never prints it.
///
/// A bare string cannot stand in for a token:
///
/// ```compile_fail
/// fn requires_token(_: &rume_data::coordination::LeaseToken) {}
/// requires_token("raw-lease-token");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct LeaseToken(Zeroizing<String>);

impl LeaseToken {
    /// Wraps the token a claim query returned.
    ///
    /// Only claim paths should call this.
    pub fn mint(raw: impl Into<String>) -> Self {
        Self(Zeroizing::new(raw.into()))
    }

    /// Returns the token for binding into a SQL predicate.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether the token is empty (an invalid claim result).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl serde::Serialize for LeaseToken {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for LeaseToken {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::mint)
    }
}

impl std::ops::Deref for LeaseToken {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for LeaseToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LeaseToken([REDACTED])")
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn round_trips_and_redacts() {
        let token = LeaseToken::mint("lease-123");
        assert_eq!(token.as_str(), "lease-123");
        assert!(!token.is_empty());
        assert_eq!(format!("{token:?}"), "LeaseToken([REDACTED])");
    }

    #[test]
    fn serde_round_trips_without_exposing_debug() {
        let token = LeaseToken::mint("lease-123");
        let json = serde_json::to_string(&token).expect("serialize");
        assert_eq!(json, "\"lease-123\"");
        let back: LeaseToken = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, token);
    }

    proptest! {
        #[test]
        fn debug_is_independent_of_the_token(raw in "[!-~]{1,64}") {
            // Why: asserting "does not contain raw" is false for short strings
            // that occur inside the placeholder itself; the real invariant is
            // that the output never varies with the secret.
            prop_assert_eq!(format!("{:?}", LeaseToken::mint(raw)), "LeaseToken([REDACTED])");
        }
    }
}
