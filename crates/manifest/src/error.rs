//! Manifest errors.

use thiserror::Error;

/// Errors returned while building, validating, or serializing a manifest.
#[derive(Debug, Error)]
pub enum ManifestError {
    /// The manifest declares a schema major version this consumer cannot read.
    #[error("unsupported manifest schema major version {found} (expected {expected})")]
    UnsupportedSchemaVersion {
        /// Major version found in the manifest.
        found: u64,
        /// Major version this build understands.
        expected: u64,
    },

    /// The serialized manifest exceeds the configured output cap.
    #[error("manifest exceeds the {limit}-byte output cap")]
    TooLarge {
        /// Maximum allowed bytes.
        limit: usize,
    },

    /// Two entries of the same kind share an identity.
    #[error("duplicate {kind} entry: {name}")]
    Duplicate {
        /// Entry kind (module, route, task, ...).
        kind: &'static str,
        /// Offending identity.
        name: String,
    },

    /// A field is empty or otherwise invalid.
    #[error("invalid {field}: {reason}")]
    Invalid {
        /// Field name.
        field: &'static str,
        /// Human-readable reason.
        reason: String,
    },

    /// A module depends on a module that is not registered.
    #[error("module '{module}' depends on unregistered module '{dependency}'")]
    MissingDependency {
        /// Dependent module.
        module: String,
        /// Missing dependency.
        dependency: String,
    },

    /// JSON serialization or deserialization failed.
    #[error("manifest JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
