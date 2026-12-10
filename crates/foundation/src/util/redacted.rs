//! A wrapper that keeps secret values out of `Debug`/`Display` output.

use std::fmt;

/// Wraps a secret so it can never be printed by accident.
///
/// `Debug` and `Display` always render a placeholder; the value is only
/// reachable through [`Redacted::expose_secret`] or [`Redacted::into_inner`].
/// Use it for fields of types that derive `Debug`, where a manual redacting
/// `Debug` impl would otherwise be the only protection.
///
/// ```
/// use rume_foundation::util::Redacted;
///
/// let token = Redacted::new("hunter2".to_string());
/// assert_eq!(format!("{token:?}"), "Redacted([REDACTED])");
/// assert_eq!(token.expose_secret(), "hunter2");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    /// Wraps `value`.
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Borrows the wrapped secret.
    pub fn expose_secret(&self) -> &T {
        &self.0
    }

    /// Unwraps the secret.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Redacted([REDACTED])")
    }
}

impl<T> fmt::Display for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<T> From<T> for Redacted<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn renders_the_placeholder() {
        let value = Redacted::new(42_u8);
        assert_eq!(format!("{value:?}"), "Redacted([REDACTED])");
        assert_eq!(format!("{value}"), "[REDACTED]");
        assert_eq!(*value.expose_secret(), 42);
        assert_eq!(value.into_inner(), 42);
    }

    proptest! {
        #[test]
        fn debug_is_independent_of_the_secret(value in "[^\\x00]{1,64}") {
            // Why: "does not contain the value" is false for short strings that
            // occur inside the placeholder; the invariant is that the output
            // never varies with the secret.
            prop_assert_eq!(
                format!("{:?}", Redacted::new(value)),
                "Redacted([REDACTED])"
            );
        }

        #[test]
        fn display_is_independent_of_the_secret(value in "[^\\x00]{1,64}") {
            prop_assert_eq!(Redacted::new(value).to_string(), "[REDACTED]");
        }
    }
}
