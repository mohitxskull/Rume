//! The immutable project snapshot handed to the MCP server.

use rume_manifest::{Manifest, is_secret_key};
use serde_json::Value;

/// Everything the MCP server may expose about one project.
///
/// The CLI loads the manifest by booting the application in inspect mode and
/// optionally attaches the OpenAPI spec and merged configuration. Configuration
/// values are redacted the moment they enter the snapshot, so a secret can never
/// reach a resource or tool result.
///
/// ```
/// use rume_ai::ProjectSnapshot;
/// use rume_manifest::{Manifest, ProjectInfo};
///
/// let snapshot = ProjectSnapshot::new(Manifest::new(ProjectInfo::new("my-app")));
/// assert_eq!(snapshot.manifest().project.name, "my-app");
/// ```
#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    manifest: Manifest,
    openapi: Option<Value>,
    config: Option<Value>,
}

impl ProjectSnapshot {
    /// Creates a snapshot with only the manifest available.
    pub fn new(manifest: Manifest) -> Self {
        Self {
            manifest,
            openapi: None,
            config: None,
        }
    }

    /// Attaches the OpenAPI v3.1 JSON specification.
    pub fn with_openapi(mut self, openapi: Value) -> Self {
        self.openapi = Some(openapi);
        self
    }

    /// Attaches merged configuration, redacting secret values first.
    pub fn with_config(mut self, config: Value) -> Self {
        self.config = Some(redact_secrets(config));
        self
    }

    /// The project manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The OpenAPI spec, when loaded.
    pub fn openapi(&self) -> Option<&Value> {
        self.openapi.as_ref()
    }

    /// The redacted configuration, when loaded.
    pub fn config(&self) -> Option<&Value> {
        self.config.as_ref()
    }

    /// Whether the OpenAPI spec is available.
    pub fn has_openapi(&self) -> bool {
        self.openapi.is_some()
    }
}

/// Redacts every value whose dotted key path names a secret.
///
/// The check is path-aware: `{ "database": { "url": ... } }` is secret because
/// `database.url` is, even though the leaf key `url` alone is not.
pub fn redact_secrets(mut value: Value) -> Value {
    redact_at(&mut value, "");
    value
}

fn redact_at(value: &mut Value, path: &str) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                let full_key = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                let credential_value = item
                    .as_str()
                    .is_some_and(rume_foundation::env::secrets::value_looks_sensitive);
                if is_secret_key(&full_key) || credential_value {
                    *item = Value::String(
                        rume_foundation::env::secrets::REDACTED_PLACEHOLDER.to_string(),
                    );
                } else {
                    redact_at(item, &full_key);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_at(item, path);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn redacts_nested_secret_paths_and_keeps_public_values() {
        let redacted = redact_secrets(json!({
            "database": { "url": "postgres://user:hunter2@localhost/db", "pool_size": 5 },
            "stripe_api_key": "sk_live_secret",
            "app": { "name": "demo" },
            "servers": [{ "password": "p@ss" }, { "host": "localhost" }]
        }));

        let text = redacted.to_string();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("sk_live_secret"));
        assert!(!text.contains("p@ss"));
        assert_eq!(redacted["database"]["url"], "[REDACTED]");
        assert_eq!(redacted["database"]["pool_size"], 5);
        assert_eq!(redacted["app"]["name"], "demo");
        assert_eq!(redacted["servers"][1]["host"], "localhost");
    }

    #[test]
    fn ai_snapshot_redacts_credential_url_even_under_neutral_key() {
        let redacted = redact_secrets(json!({
            "endpoint": "postgres://admin:hunter2@db.internal/app",
            "public": "https://example.com/docs",
        }));
        assert_eq!(
            redacted["endpoint"],
            rume_foundation::env::secrets::REDACTED_PLACEHOLDER
        );
        assert_eq!(redacted["public"], "https://example.com/docs");
    }
}
