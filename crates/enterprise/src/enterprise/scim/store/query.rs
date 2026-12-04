use serde::{Deserialize, Serialize};

use super::super::SCIM_PATCH_SCHEMA;

/// Default page size when `count` is omitted from a SCIM list query.
pub(super) const DEFAULT_LIST_COUNT: usize = 100;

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

fn default_patch_schemas() -> Vec<String> {
    vec![SCIM_PATCH_SCHEMA.to_string()]
}
