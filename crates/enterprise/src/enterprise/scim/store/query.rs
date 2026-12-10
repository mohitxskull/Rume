use serde::{Deserialize, Serialize};

use super::super::SCIM_PATCH_SCHEMA;
use super::error::ScimStoreError;

/// Default page size when `count` is omitted from a SCIM list query.
pub(super) const DEFAULT_LIST_COUNT: usize = 100;

/// Maximum accepted `count` page size (RFC 7644 leaves it server-defined).
pub const MAX_LIST_COUNT: usize = 200;

/// Maximum number of operations accepted in a single RFC 7644 §3.5.2 PATCH request.
pub const MAX_PATCH_OPERATIONS: usize = 100;

/// Maximum number of entries accepted in a per-resource multi-valued attribute.
pub const MAX_MULTI_VALUED: usize = 1000;

/// Pagination and filtering query parameters for SCIM list endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScimListQuery {
    /// Optional SCIM filter expression.
    pub filter: Option<String>,
    /// 1-based index of the first resource.
    pub start_index: usize,
    /// Maximum resources to return.
    pub count: Option<usize>,
}

impl Default for ScimListQuery {
    fn default() -> Self {
        Self {
            filter: None,
            start_index: 1,
            count: None,
        }
    }
}

impl ScimListQuery {
    /// Validates server-defined pagination bounds.
    pub fn validate(&self) -> Result<(), ScimStoreError> {
        if self.count.is_some_and(|count| count > MAX_LIST_COUNT) {
            return Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidValue"),
                detail: format!("count must not exceed {MAX_LIST_COUNT}"),
            });
        }
        Ok(())
    }
}

/// A single RFC 7644 §3.5.2 PATCH operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimPatchOp {
    /// Patch operation (`add`, `remove`, or `replace`).
    pub op: String,
    /// Optional attribute path.
    #[serde(default)]
    pub path: Option<String>,
    /// Operation value.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

/// RFC 7644 §3.5.2 PatchOp request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScimPatchRequest {
    /// Schema URNs.
    #[serde(default = "default_patch_schemas")]
    pub schemas: Vec<String>,
    /// Patch operations to apply.
    #[serde(rename = "Operations")]
    pub operations: Vec<ScimPatchOp>,
}

impl ScimPatchRequest {
    /// Validates server-defined PATCH bounds before any operation is applied.
    pub fn validate(&self) -> Result<(), ScimStoreError> {
        if self.operations.len() > MAX_PATCH_OPERATIONS {
            return Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidValue"),
                detail: format!(
                    "PATCH must not contain more than {MAX_PATCH_OPERATIONS} operations"
                ),
            });
        }
        Ok(())
    }
}

fn default_patch_schemas() -> Vec<String> {
    vec![SCIM_PATCH_SCHEMA.to_string()]
}
