//! Configuration entries.
//!
//! Rume manifests never carry configuration values. Each entry describes a
//! key, where it came from, whether it is sensitive, and whether it is
//! required. Values are resolved at runtime, redacted by the existing
//! environment and config machinery.

use serde::{Deserialize, Serialize};

/// A configuration key description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEntry {
    /// Dotted key (e.g. `database.url`).
    pub key: String,
    /// Provenance (`env`, `file:config/app.toml`, `default`, ...).
    pub source: String,
    /// Whether the value is sensitive and must always be redacted.
    pub secret: bool,
    /// Whether the application fails to boot without it.
    pub required: bool,
    /// A safe default, already redacted. Never a secret value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl ConfigEntry {
    /// Creates a non-secret, non-required entry with an unknown source.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            source: "unknown".to_string(),
            secret: false,
            required: false,
            default: None,
        }
    }

    /// Sets the provenance string.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = source.into();
        self
    }

    /// Marks the entry as sensitive.
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    /// Marks the entry as required.
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Marks the entry sensitive if its key looks sensitive.
    pub fn detect_secret(self) -> Self {
        if is_secret_key(&self.key) {
            self.secret()
        } else {
            self
        }
    }

    /// Sets a safe (already redacted) default.
    pub fn with_default(mut self, default: impl Into<String>) -> Self {
        self.default = Some(default.into());
        self
    }
}

/// Component words that mark a configuration key as sensitive.
const SECRET_WORDS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "credential",
    "credentials",
    "private_key",
    "api_key",
    "apikey",
    "access_key",
    "secret_key",
    "session_key",
    "encryption_key",
    "signing_key",
    "database_url",
    "redis_url",
    "broker_url",
    "dsn",
];

/// Returns `true` when a configuration key names a sensitive value.
///
/// The match is on lowercased key segments separated by `.`, `_`, or `-`, so
/// `STRIPE_API_KEY` and `auth.session_key` are sensitive while `TOKENIZER_MODEL`
/// is not (the segment is `tokenizer`, not `token`).
pub fn is_secret_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase();
    let segments: Vec<&str> = normalized
        .split(['.', '_', '-'])
        .filter(|s| !s.is_empty())
        .collect();

    // Check every contiguous segment window so `STRIPE_API_KEY` matches the
    // `api_key` entry while `TOKENIZER_MODEL` does not match `token`.
    for start in 0..segments.len() {
        let mut joined = String::new();
        for segment in &segments[start..] {
            if !joined.is_empty() {
                joined.push('_');
            }
            joined.push_str(segment);
            if SECRET_WORDS.contains(&joined.as_str()) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_secret_keys_without_false_positives_on_tokenizer() {
        for key in [
            "DATABASE_URL",
            "STRIPE_API_KEY",
            "auth.session_key",
            "redis.url",
            "smtp-password",
            "APP_SECRET",
        ] {
            assert!(is_secret_key(key), "{key} should be secret");
        }

        for key in ["TOKENIZER_MODEL", "app.name", "server.port", "LOG_LEVEL"] {
            assert!(!is_secret_key(key), "{key} should not be secret");
        }
    }

    #[test]
    fn detect_secret_sets_the_flag_from_the_key() {
        assert!(ConfigEntry::new("REDIS_URL").detect_secret().secret);
        assert!(!ConfigEntry::new("server.port").detect_secret().secret);
    }
}
