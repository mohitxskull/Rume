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

/// Returns `true` when a configuration key names a sensitive value.
///
/// Delegates to the single segment-aware heuristic in
/// [`rume_foundation::env::secrets::is_secret_key`] so the manifest, the CLI,
/// observability, and AI snapshots can never disagree about what is a secret.
pub use rume_foundation::env::secrets::is_secret_key;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_detects_nats_url_rabbitmq_url_mysql_url_app_key_as_secret() {
        for key in ["NATS_URL", "RABBITMQ_URL", "MYSQL_URL", "APP_KEY"] {
            assert!(is_secret_key(key), "{key} must be secret");
        }
        assert!(!is_secret_key("SESSION_TTL"));
    }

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
