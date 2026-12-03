//! Installed application packages.

use serde::{Deserialize, Serialize};

/// An installed Rume package recorded in the manifest.
///
/// Packages are explicit values passed to `RumeBuilder::package`; the manifest
/// is the only place they are enumerated, never a global registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageEntry {
    /// Unique package name.
    pub name: String,
    /// Package version.
    pub version: String,
    /// Rume version requirement the package declared, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rume_version_req: Option<String>,
}

impl PackageEntry {
    /// Creates a package entry with no Rume version requirement.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            rume_version_req: None,
        }
    }

    /// Sets the Rume version requirement the package declared.
    pub fn with_rume_version_req(mut self, requirement: impl Into<String>) -> Self {
        self.rume_version_req = Some(requirement.into());
        self
    }
}
