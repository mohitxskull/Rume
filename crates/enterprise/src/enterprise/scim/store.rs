//! SCIM 2.0 resource storage trait and in-memory implementation.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    SCIM_GROUP_SCHEMA, SCIM_PATCH_SCHEMA, SCIM_USER_SCHEMA, ScimEmail, ScimErrorResponse,
    ScimFilter, ScimGroup, ScimListResponse, ScimMember, ScimMeta, ScimName, ScimRole, ScimUser,
};

/// Default page size when `count` is omitted from a SCIM list query.
const DEFAULT_LIST_COUNT: usize = 100;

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

/// Errors returned by [`ScimStore`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ScimStoreError {
    /// The requested resource does not exist.
    #[error("{resource_type} '{id}' not found")]
    NotFound {
        /// Resource type (`User` or `Group`).
        resource_type: &'static str,
        /// Resource identifier.
        id: String,
    },
    /// The write conflicts with the current resource state.
    #[error("conflict: {detail}")]
    Conflict {
        /// Conflict details.
        detail: String,
    },
    /// An `If-Match` precondition failed.
    #[error("precondition failed: {detail}")]
    PreconditionFailed {
        /// Precondition details.
        detail: String,
    },
    /// The request is malformed.
    #[error("bad request: {detail}")]
    BadRequest {
        /// Optional SCIM error type.
        scim_type: Option<&'static str>,
        /// Error details.
        detail: String,
    },
    /// An internal store error occurred.
    #[error("internal store error: {0}")]
    Internal(String),
}

impl ScimStoreError {
    /// Returns the HTTP status code corresponding to this error.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound { .. } => 404,
            Self::Conflict { .. } => 409,
            Self::PreconditionFailed { .. } => 412,
            Self::BadRequest { .. } => 400,
            Self::Internal(_) => 500,
        }
    }

    /// Converts this error into an RFC 7644 [`ScimErrorResponse`].
    pub fn to_scim_error(&self) -> ScimErrorResponse {
        match self {
            Self::NotFound { .. } => ScimErrorResponse::new(404, None, Some(&self.to_string())),
            Self::Conflict { detail } => {
                ScimErrorResponse::new(409, Some("uniqueness"), Some(detail))
            }
            Self::PreconditionFailed { detail } => ScimErrorResponse::new(412, None, Some(detail)),
            Self::BadRequest { scim_type, detail } => {
                ScimErrorResponse::new(400, *scim_type, Some(detail))
            }
            Self::Internal(detail) => ScimErrorResponse::new(500, None, Some(detail)),
        }
    }
}

/// Evaluates an RFC 9110 / RFC 7644 `If-Match` header value (possibly comma-folded from
/// multiple header lines) against a resource's current ETag using quote-aware splitting
/// so commas inside quoted entity tags (e.g. `"v1,2"`) are preserved intact (`P2-08`).
pub fn if_match_satisfies(if_match: &str, current_etag: Option<&str>) -> bool {
    let mut candidates: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let bytes = if_match.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                let token = if_match[start..idx].trim();
                if !token.is_empty() {
                    candidates.push(token);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if in_quotes {
        return false;
    }
    let tail = if_match[start..].trim();
    if !tail.is_empty() {
        candidates.push(tail);
    }
    if candidates.is_empty() {
        return false;
    }

    let Some(current) = current_etag else {
        return candidates.contains(&"*");
    };
    let current_norm = current.trim().strip_prefix("W/").unwrap_or(current.trim());
    candidates.into_iter().any(|candidate| {
        if candidate == "*" {
            return true;
        }
        let cand_norm = candidate.strip_prefix("W/").unwrap_or(candidate);
        cand_norm == current_norm
    })
}

fn check_expected_version(
    expected_version: Option<&str>,
    current_version: Option<&str>,
) -> Result<(), ScimStoreError> {
    if let Some(expected) = expected_version
        && !if_match_satisfies(expected, current_version)
    {
        return Err(ScimStoreError::PreconditionFailed {
            detail: "resource version does not match If-Match precondition".into(),
        });
    }
    Ok(())
}

/// Asynchronous SCIM 2.0 User and Group persistence interface.
pub trait ScimStore: Send + Sync {
    /// Creates a user.
    fn create_user(&self, user: ScimUser) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>>;
    /// Fetches a user by ID.
    fn get_user(&self, id: &str) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>>;
    /// Replaces a user, optionally checking its ETag version.
    fn replace_user<'a>(
        &'a self,
        id: &'a str,
        user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Applies a PATCH to a user, optionally checking its ETag version.
    fn patch_user<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>>;
    /// Deletes a user, optionally checking its ETag version.
    fn delete_user<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>>;
    /// Lists users matching the query.
    fn list_users(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimUser>, ScimStoreError>>;

    /// Creates a group.
    fn create_group(&self, group: ScimGroup) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>>;
    /// Fetches a group by ID.
    fn get_group(&self, id: &str) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>>;
    /// Replaces a group, optionally checking its ETag version.
    fn replace_group<'a>(
        &'a self,
        id: &'a str,
        group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Applies a PATCH to a group, optionally checking its ETag version.
    fn patch_group<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>>;
    /// Deletes a group, optionally checking its ETag version.
    fn delete_group<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>>;
    /// Lists groups matching the query.
    fn list_groups(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimGroup>, ScimStoreError>>;
}

impl<T: ScimStore + ?Sized> ScimStore for Arc<T> {
    fn create_user(&self, user: ScimUser) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>> {
        (**self).create_user(user)
    }
    fn get_user(&self, id: &str) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>> {
        (**self).get_user(id)
    }
    fn replace_user<'a>(
        &'a self,
        id: &'a str,
        user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).replace_user(id, user, expected_version)
    }
    fn patch_user<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        (**self).patch_user(id, patch, expected_version)
    }
    fn delete_user<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        (**self).delete_user(id, expected_version)
    }
    fn list_users(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimUser>, ScimStoreError>> {
        (**self).list_users(query)
    }
    fn create_group(&self, group: ScimGroup) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>> {
        (**self).create_group(group)
    }
    fn get_group(&self, id: &str) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>> {
        (**self).get_group(id)
    }
    fn replace_group<'a>(
        &'a self,
        id: &'a str,
        group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).replace_group(id, group, expected_version)
    }
    fn patch_group<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        (**self).patch_group(id, patch, expected_version)
    }
    fn delete_group<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        (**self).delete_group(id, expected_version)
    }
    fn list_groups(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimGroup>, ScimStoreError>> {
        (**self).list_groups(query)
    }
}

#[derive(Debug, Default)]
struct StoreInner {
    users: HashMap<String, ScimUser>,
    groups: HashMap<String, ScimGroup>,
    versions: HashMap<String, u64>,
}

impl StoreInner {
    fn next_version(&mut self, key: &str) -> String {
        let entry = self.versions.entry(key.to_string()).or_insert(0);
        *entry += 1;
        format!("W/\"v{}\"", *entry)
    }
}

/// Thread-safe in-memory [`ScimStore`] for testing and embedded provisioning.
#[derive(Debug, Clone, Default)]
pub struct InMemoryScimStore {
    inner: Arc<RwLock<StoreInner>>,
}

impl InMemoryScimStore {
    /// Creates an empty in-memory SCIM store.
    pub fn new() -> Self {
        Self::default()
    }
}

fn parse_optional_filter(filter: Option<&str>) -> Result<Option<ScimFilter>, ScimStoreError> {
    filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            ScimFilter::parse(s).map_err(|e| ScimStoreError::BadRequest {
                scim_type: Some("invalidFilter"),
                detail: e.to_string(),
            })
        })
        .transpose()
}

fn paginate<T>(mut items: Vec<T>, query: &ScimListQuery) -> ScimListResponse<T> {
    let total_results = items.len();
    let start_index = query.start_index.max(1);
    let offset = start_index - 1;
    let count = query.count.unwrap_or(DEFAULT_LIST_COUNT);

    let page = if offset >= total_results || count == 0 {
        Vec::new()
    } else {
        items.drain(offset..).take(count).collect()
    };

    ScimListResponse::new(page, total_results, start_index)
}

fn stamp_meta(
    meta: Option<ScimMeta>,
    resource_type: &str,
    location: String,
    version: String,
) -> Option<ScimMeta> {
    let mut m = meta.unwrap_or_else(|| ScimMeta {
        resource_type: resource_type.to_string(),
        ..Default::default()
    });
    if m.resource_type.is_empty() {
        m.resource_type = resource_type.to_string();
    }
    m.location = Some(location);
    m.version = Some(version);
    Some(m)
}

fn validate_patch_schemas(schemas: &[String]) -> Result<(), ScimStoreError> {
    if !schemas.iter().any(|s| s == SCIM_PATCH_SCHEMA) {
        return Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidSyntax"),
            detail: format!("PATCH request must include schema '{SCIM_PATCH_SCHEMA}'"),
        });
    }
    Ok(())
}

/// Parses a targeted SCIM value-path filter of the form `<attr>[value eq "<target>"]`
/// (or single-quoted `'<target>'`), preserving the exact case of `<target>`.
fn parse_value_eq_path(raw_path: &str) -> Option<(String, String)> {
    let trimmed = raw_path.trim();
    let open = trimmed.find('[')?;
    if !trimmed.ends_with(']') {
        return None;
    }
    let attr = trimmed[..open].trim().to_ascii_lowercase();
    let expr = trimmed[open + 1..trimmed.len() - 1].trim();

    let rest = expr
        .get(..5)
        .filter(|s| s.eq_ignore_ascii_case("value"))
        .map(|_| &expr[5..])?;
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest
        .get(..2)
        .filter(|s| s.eq_ignore_ascii_case("eq"))
        .map(|_| &rest[2..])?;
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let val_raw = rest.trim_start();
    let quote = val_raw.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    let mut chars = val_raw[1..].chars();
    let mut closed = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            let escaped = chars.next()?;
            out.push(escaped);
        } else if c == quote {
            closed = true;
            break;
        } else {
            out.push(c);
        }
    }
    if !closed || !chars.as_str().trim().is_empty() {
        return None;
    }
    Some((attr, out))
}

fn apply_user_patch_op(user: &mut ScimUser, op: &ScimPatchOp) -> Result<(), ScimStoreError> {
    let verb = op.op.to_ascii_lowercase();
    if !matches!(verb.as_str(), "add" | "replace" | "remove") {
        return Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidSyntax"),
            detail: format!("unsupported patch op '{}'", op.op),
        });
    }

    if let Some(raw_path) = op.path.as_deref()
        && let Some((attr, target)) = parse_value_eq_path(raw_path)
    {
        if verb != "remove" {
            return Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidPath"),
                detail: format!("filtered path '{raw_path}' is only supported for remove"),
            });
        }
        return match attr.as_str() {
            "emails" => {
                user.emails
                    .retain(|e| !e.value.eq_ignore_ascii_case(&target));
                Ok(())
            }
            "roles" => {
                user.roles
                    .retain(|r| r.value.as_deref() != Some(target.as_str()));
                Ok(())
            }
            _ => Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidPath"),
                detail: format!("unsupported User patch path '{raw_path}'"),
            }),
        };
    }

    match op.path.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => {
            if verb == "remove" {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("noTarget"),
                    detail: "remove operation requires a path".into(),
                });
            }
            let obj = op
                .value
                .as_ref()
                .and_then(|v| v.as_object())
                .ok_or_else(|| ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "patch without path requires an object value".into(),
                })?;
            for (k, v) in obj {
                if let Some(sub_obj) = v.as_object() {
                    for (sub_k, sub_v) in sub_obj {
                        apply_user_patch_op(
                            user,
                            &ScimPatchOp {
                                op: op.op.clone(),
                                path: Some(format!("{k}.{sub_k}")),
                                value: Some(sub_v.clone()),
                            },
                        )?;
                    }
                } else {
                    apply_user_patch_op(
                        user,
                        &ScimPatchOp {
                            op: op.op.clone(),
                            path: Some(k.clone()),
                            value: Some(v.clone()),
                        },
                    )?;
                }
            }
            Ok(())
        }
        Some("active") => {
            if verb == "remove" {
                user.active = false;
            } else {
                user.active = op.value.as_ref().and_then(|v| v.as_bool()).ok_or_else(|| {
                    ScimStoreError::BadRequest {
                        scim_type: Some("invalidValue"),
                        detail: "active must be a boolean".into(),
                    }
                })?;
            }
            Ok(())
        }
        Some("username") => {
            if verb == "remove" {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("mutability"),
                    detail: "userName cannot be removed".into(),
                });
            }
            let new_name = op
                .value
                .as_ref()
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "userName must be a non-empty string".into(),
                })?;
            user.user_name = new_name;
            Ok(())
        }
        Some("displayname") => {
            user.display_name = if verb == "remove" {
                None
            } else {
                Some(
                    op.value
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .ok_or_else(|| ScimStoreError::BadRequest {
                            scim_type: Some("invalidValue"),
                            detail: "displayName must be a string".into(),
                        })?,
                )
            };
            Ok(())
        }
        Some("externalid") => {
            user.external_id = if verb == "remove" {
                None
            } else {
                Some(
                    op.value
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .ok_or_else(|| ScimStoreError::BadRequest {
                            scim_type: Some("invalidValue"),
                            detail: "externalId must be a string".into(),
                        })?,
                )
            };
            Ok(())
        }
        Some("name.formatted") | Some("name.familyname") | Some("name.givenname") => {
            let path = op.path.as_deref().unwrap_or("").to_ascii_lowercase();
            let name = user.name.get_or_insert_with(ScimName::default);
            let val = if verb == "remove" {
                None
            } else {
                Some(
                    op.value
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .ok_or_else(|| ScimStoreError::BadRequest {
                            scim_type: Some("invalidValue"),
                            detail: "name sub-attribute must be a string".into(),
                        })?,
                )
            };
            match path.as_str() {
                "name.formatted" => name.formatted = val,
                "name.familyname" => name.family_name = val,
                "name.givenname" => name.given_name = val,
                _ => {}
            }
            Ok(())
        }
        Some("emails") => {
            if verb == "remove" {
                user.emails.clear();
            } else {
                let emails: Vec<ScimEmail> = op
                    .value
                    .as_ref()
                    .ok_or_else(|| ScimStoreError::BadRequest {
                        scim_type: Some("invalidValue"),
                        detail: "emails patch requires a value".into(),
                    })
                    .and_then(|v| {
                        serde_json::from_value(v.clone()).map_err(|e| ScimStoreError::BadRequest {
                            scim_type: Some("invalidValue"),
                            detail: e.to_string(),
                        })
                    })?;
                if verb == "add" {
                    for email in emails {
                        if !user
                            .emails
                            .iter()
                            .any(|existing| existing.value.eq_ignore_ascii_case(&email.value))
                        {
                            user.emails.push(email);
                        }
                    }
                } else {
                    user.emails = emails;
                }
            }
            Ok(())
        }
        Some("roles") => {
            if verb == "remove" {
                user.roles.clear();
            } else {
                let roles: Vec<ScimRole> = op
                    .value
                    .as_ref()
                    .ok_or_else(|| ScimStoreError::BadRequest {
                        scim_type: Some("invalidValue"),
                        detail: "roles patch requires a value".into(),
                    })
                    .and_then(|v| {
                        serde_json::from_value(v.clone()).map_err(|e| ScimStoreError::BadRequest {
                            scim_type: Some("invalidValue"),
                            detail: e.to_string(),
                        })
                    })?;
                if verb == "add" {
                    for role in roles {
                        if !user
                            .roles
                            .iter()
                            .any(|existing| existing.value == role.value)
                        {
                            user.roles.push(role);
                        }
                    }
                } else {
                    user.roles = roles;
                }
            }
            Ok(())
        }
        Some(other) => Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidPath"),
            detail: format!("unsupported User patch path '{other}'"),
        }),
    }
}

fn apply_group_patch_op(group: &mut ScimGroup, op: &ScimPatchOp) -> Result<(), ScimStoreError> {
    let verb = op.op.to_ascii_lowercase();
    if !matches!(verb.as_str(), "add" | "replace" | "remove") {
        return Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidSyntax"),
            detail: format!("unsupported patch op '{}'", op.op),
        });
    }

    if let Some(raw_path) = op.path.as_deref()
        && let Some((attr, target)) = parse_value_eq_path(raw_path)
    {
        if verb != "remove" {
            return Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidPath"),
                detail: format!("filtered path '{raw_path}' is only supported for remove"),
            });
        }
        return match attr.as_str() {
            "members" => {
                group.members.retain(|m| m.value != target);
                Ok(())
            }
            _ => Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidPath"),
                detail: format!("unsupported Group patch path '{raw_path}'"),
            }),
        };
    }

    match op.path.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => {
            if verb == "remove" {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("noTarget"),
                    detail: "remove operation requires a path".into(),
                });
            }
            let obj = op
                .value
                .as_ref()
                .and_then(|v| v.as_object())
                .ok_or_else(|| ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "patch without path requires an object value".into(),
                })?;
            for (k, v) in obj {
                apply_group_patch_op(
                    group,
                    &ScimPatchOp {
                        op: op.op.clone(),
                        path: Some(k.clone()),
                        value: Some(v.clone()),
                    },
                )?;
            }
            Ok(())
        }
        Some("displayname") => {
            if verb == "remove" {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("mutability"),
                    detail: "displayName cannot be removed".into(),
                });
            }
            let new_name = op
                .value
                .as_ref()
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "displayName must be a non-empty string".into(),
                })?;
            group.display_name = new_name;
            Ok(())
        }
        Some("members") => {
            if verb == "remove" {
                group.members.clear();
            } else {
                let members: Vec<ScimMember> = op
                    .value
                    .as_ref()
                    .ok_or_else(|| ScimStoreError::BadRequest {
                        scim_type: Some("invalidValue"),
                        detail: "members patch requires a value".into(),
                    })
                    .and_then(|v| {
                        serde_json::from_value(v.clone()).map_err(|e| ScimStoreError::BadRequest {
                            scim_type: Some("invalidValue"),
                            detail: e.to_string(),
                        })
                    })?;
                if verb == "add" {
                    for member in members {
                        if !group
                            .members
                            .iter()
                            .any(|existing| existing.value == member.value)
                        {
                            group.members.push(member);
                        }
                    }
                } else {
                    group.members = dedup_members(members);
                }
            }
            Ok(())
        }
        Some(other) => Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidPath"),
            detail: format!("unsupported Group patch path '{other}'"),
        }),
    }
}

fn dedup_members(members: Vec<ScimMember>) -> Vec<ScimMember> {
    let mut deduped: Vec<ScimMember> = Vec::with_capacity(members.len());
    for member in members {
        if !deduped
            .iter()
            .any(|existing| existing.value == member.value)
        {
            deduped.push(member);
        }
    }
    deduped
}

impl ScimStore for InMemoryScimStore {
    fn create_user(&self, mut user: ScimUser) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>> {
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;

            user.user_name = user.user_name.trim().to_string();
            if user.user_name.is_empty() {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "userName cannot be empty".into(),
                });
            }
            if user.id.is_empty() {
                user.id = uuid::Uuid::new_v4().to_string();
            }
            if inner.users.contains_key(&user.id) {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with id '{}' already exists", user.id),
                });
            }
            if inner
                .users
                .values()
                .any(|u| u.user_name.eq_ignore_ascii_case(&user.user_name))
            {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with userName '{}' already exists", user.user_name),
                });
            }
            if user.schemas.is_empty() {
                user.schemas.push(SCIM_USER_SCHEMA.to_string());
            }
            let ver = inner.next_version(&format!("user:{}", user.id));
            user.meta = stamp_meta(
                user.meta.take(),
                "User",
                format!("/scim/v2/Users/{}", user.id),
                ver,
            );
            inner.users.insert(user.id.clone(), user.clone());
            Ok(user)
        })
    }

    fn get_user(&self, id: &str) -> BoxFuture<'_, Result<ScimUser, ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            inner
                .users
                .get(&id)
                .cloned()
                .ok_or(ScimStoreError::NotFound {
                    resource_type: "User",
                    id,
                })
        })
    }

    fn replace_user<'a>(
        &'a self,
        id: &'a str,
        mut user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            user.user_name = user.user_name.trim().to_string();
            if user.user_name.is_empty() {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "userName cannot be empty".into(),
                });
            }
            let existing = inner
                .users
                .get(&id)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "User",
                    id: id.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            if inner
                .users
                .values()
                .any(|u| u.id != id && u.user_name.eq_ignore_ascii_case(&user.user_name))
            {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with userName '{}' already exists", user.user_name),
                });
            }
            user.id = id.clone();
            if user.schemas.is_empty() {
                user.schemas.push(SCIM_USER_SCHEMA.to_string());
            }
            let ver = inner.next_version(&format!("user:{id}"));
            user.meta = stamp_meta(
                user.meta.take(),
                "User",
                format!("/scim/v2/Users/{id}"),
                ver,
            );
            inner.users.insert(id, user.clone());
            Ok(user)
        })
    }

    fn patch_user<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            validate_patch_schemas(&patch.schemas)?;
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut user =
                inner
                    .users
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| ScimStoreError::NotFound {
                        resource_type: "User",
                        id: id.clone(),
                    })?;
            check_expected_version(
                expected_version,
                user.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            for op in &patch.operations {
                apply_user_patch_op(&mut user, op)?;
            }
            if inner
                .users
                .values()
                .any(|u| u.id != id && u.user_name.eq_ignore_ascii_case(&user.user_name))
            {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with userName '{}' already exists", user.user_name),
                });
            }
            let ver = inner.next_version(&format!("user:{id}"));
            user.meta = stamp_meta(
                user.meta.take(),
                "User",
                format!("/scim/v2/Users/{id}"),
                ver,
            );
            inner.users.insert(id, user.clone());
            Ok(user)
        })
    }

    fn delete_user<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let existing = inner
                .users
                .get(&id)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "User",
                    id: id.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            inner.users.remove(&id);
            inner.versions.remove(&format!("user:{id}"));
            let mut affected_groups = Vec::new();
            for (group_id, group) in &mut inner.groups {
                let before = group.members.len();
                group.members.retain(|m| m.value != id);
                if group.members.len() != before {
                    affected_groups.push(group_id.clone());
                }
            }
            for group_id in affected_groups {
                let ver = inner.next_version(&format!("group:{group_id}"));
                if let Some(group) = inner.groups.get_mut(&group_id) {
                    group.meta = stamp_meta(
                        group.meta.take(),
                        "Group",
                        format!("/scim/v2/Groups/{group_id}"),
                        ver,
                    );
                }
            }
            Ok(())
        })
    }

    fn list_users(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimUser>, ScimStoreError>> {
        Box::pin(async move {
            let parsed = parse_optional_filter(query.filter.as_deref())?;
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut matched: Vec<ScimUser> = inner
                .users
                .values()
                .filter(|u| parsed.as_ref().is_none_or(|f| f.matches_user(u)))
                .cloned()
                .collect();
            matched.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(paginate(matched, &query))
        })
    }

    fn create_group(
        &self,
        mut group: ScimGroup,
    ) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>> {
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;

            group.display_name = group.display_name.trim().to_string();
            if group.display_name.is_empty() {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "displayName cannot be empty".into(),
                });
            }
            if group.id.is_empty() {
                group.id = uuid::Uuid::new_v4().to_string();
            }
            if inner.groups.contains_key(&group.id) {
                return Err(ScimStoreError::Conflict {
                    detail: format!("Group with id '{}' already exists", group.id),
                });
            }
            if inner
                .groups
                .values()
                .any(|g| g.display_name.eq_ignore_ascii_case(&group.display_name))
            {
                return Err(ScimStoreError::Conflict {
                    detail: format!(
                        "Group with displayName '{}' already exists",
                        group.display_name
                    ),
                });
            }
            if group.schemas.is_empty() {
                group.schemas.push(SCIM_GROUP_SCHEMA.to_string());
            }
            group.members = dedup_members(group.members);
            let ver = inner.next_version(&format!("group:{}", group.id));
            group.meta = stamp_meta(
                group.meta.take(),
                "Group",
                format!("/scim/v2/Groups/{}", group.id),
                ver,
            );
            inner.groups.insert(group.id.clone(), group.clone());
            Ok(group)
        })
    }

    fn get_group(&self, id: &str) -> BoxFuture<'_, Result<ScimGroup, ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            inner
                .groups
                .get(&id)
                .cloned()
                .ok_or(ScimStoreError::NotFound {
                    resource_type: "Group",
                    id,
                })
        })
    }

    fn replace_group<'a>(
        &'a self,
        id: &'a str,
        mut group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            group.display_name = group.display_name.trim().to_string();
            if group.display_name.is_empty() {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "displayName cannot be empty".into(),
                });
            }
            let existing = inner
                .groups
                .get(&id)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "Group",
                    id: id.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            if inner
                .groups
                .values()
                .any(|g| g.id != id && g.display_name.eq_ignore_ascii_case(&group.display_name))
            {
                return Err(ScimStoreError::Conflict {
                    detail: format!(
                        "Group with displayName '{}' already exists",
                        group.display_name
                    ),
                });
            }
            group.id = id.clone();
            if group.schemas.is_empty() {
                group.schemas.push(SCIM_GROUP_SCHEMA.to_string());
            }
            group.members = dedup_members(group.members);
            let ver = inner.next_version(&format!("group:{id}"));
            group.meta = stamp_meta(
                group.meta.take(),
                "Group",
                format!("/scim/v2/Groups/{id}"),
                ver,
            );
            inner.groups.insert(id, group.clone());
            Ok(group)
        })
    }

    fn patch_group<'a>(
        &'a self,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            validate_patch_schemas(&patch.schemas)?;
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut group =
                inner
                    .groups
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| ScimStoreError::NotFound {
                        resource_type: "Group",
                        id: id.clone(),
                    })?;
            check_expected_version(
                expected_version,
                group.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            for op in &patch.operations {
                apply_group_patch_op(&mut group, op)?;
            }
            if inner
                .groups
                .values()
                .any(|g| g.id != id && g.display_name.eq_ignore_ascii_case(&group.display_name))
            {
                return Err(ScimStoreError::Conflict {
                    detail: format!(
                        "Group with displayName '{}' already exists",
                        group.display_name
                    ),
                });
            }
            let ver = inner.next_version(&format!("group:{id}"));
            group.meta = stamp_meta(
                group.meta.take(),
                "Group",
                format!("/scim/v2/Groups/{id}"),
                ver,
            );
            inner.groups.insert(id, group.clone());
            Ok(group)
        })
    }

    fn delete_group<'a>(
        &'a self,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let existing = inner
                .groups
                .get(&id)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "Group",
                    id: id.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            inner.groups.remove(&id);
            inner.versions.remove(&format!("group:{id}"));
            Ok(())
        })
    }

    fn list_groups(
        &self,
        query: ScimListQuery,
    ) -> BoxFuture<'_, Result<ScimListResponse<ScimGroup>, ScimStoreError>> {
        Box::pin(async move {
            let parsed = parse_optional_filter(query.filter.as_deref())?;
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut matched: Vec<ScimGroup> = inner
                .groups
                .values()
                .filter(|g| parsed.as_ref().is_none_or(|f| f.matches_group(g)))
                .cloned()
                .collect();
            matched.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(paginate(matched, &query))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scim_store_cleans_versions_validates_names_patches_nested_and_dedups_members() {
        let store = InMemoryScimStore::new();

        // Empty userName / displayName rejected on create
        assert!(matches!(
            store.create_user(ScimUser::new("", "   ")).await,
            Err(ScimStoreError::BadRequest { .. })
        ));
        assert!(matches!(
            store.create_group(ScimGroup::new("", "")).await,
            Err(ScimStoreError::BadRequest { .. })
        ));

        let user = store.create_user(ScimUser::new("", "alice")).await.unwrap();
        // Empty userName rejected on replace
        assert!(matches!(
            store
                .replace_user(&user.id, ScimUser::new(&user.id, ""), None)
                .await,
            Err(ScimStoreError::BadRequest { .. })
        ));

        // Nested object traversal in pathless PATCH
        let patched = store
            .patch_user(
                &user.id,
                ScimPatchRequest {
                    schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
                    operations: vec![ScimPatchOp {
                        op: "replace".to_string(),
                        path: None,
                        value: Some(serde_json::json!({
                            "name": { "givenName": "Alice", "familyName": "Smith" }
                        })),
                    }],
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            patched.name.as_ref().and_then(|n| n.given_name.as_deref()),
            Some("Alice")
        );
        assert_eq!(
            patched.name.as_ref().and_then(|n| n.family_name.as_deref()),
            Some("Smith")
        );

        // Stale expected_version fails atomically with PreconditionFailed (412)
        assert!(matches!(
            store.delete_user(&user.id, Some("W/\"v1\"")).await,
            Err(ScimStoreError::PreconditionFailed { .. })
        ));

        // Delete removes version entry (no memory leak)
        let current_ver = patched
            .meta
            .as_ref()
            .and_then(|m| m.version.as_deref())
            .unwrap();
        store
            .delete_user(&user.id, Some(current_ver))
            .await
            .unwrap();
        assert!(
            !store
                .inner
                .read()
                .unwrap()
                .versions
                .contains_key(&format!("user:{}", user.id))
        );

        // Group member deduplication on `add` PATCH and version cleanup on delete
        let group = store.create_group(ScimGroup::new("", "Eng")).await.unwrap();
        assert!(matches!(
            store
                .replace_group(&group.id, ScimGroup::new(&group.id, "  "), None)
                .await,
            Err(ScimStoreError::BadRequest { .. })
        ));

        let add_member = || ScimPatchRequest {
            schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
            operations: vec![ScimPatchOp {
                op: "add".to_string(),
                path: Some("members".to_string()),
                value: Some(serde_json::json!([{ "value": "u1", "display": "Alice" }])),
            }],
        };
        let g1 = store
            .patch_group(&group.id, add_member(), None)
            .await
            .unwrap();
        let g2 = store
            .patch_group(&group.id, add_member(), None)
            .await
            .unwrap();
        assert_eq!(g1.members.len(), 1);
        assert_eq!(g2.members.len(), 1);

        store.delete_group(&group.id, None).await.unwrap();
        assert!(
            !store
                .inner
                .read()
                .unwrap()
                .versions
                .contains_key(&format!("group:{}", group.id))
        );
    }

    #[test]
    fn if_match_satisfies_handles_quoted_commas_and_folded_lists() {
        // Comma inside quoted ETag must NOT split the entity tag.
        assert!(if_match_satisfies("\"v1,2\"", Some("\"v1,2\"")));
        assert!(!if_match_satisfies("\"v1,2\"", Some("\"v1\"")));
        assert!(!if_match_satisfies("\"v1,2\"", Some("\"2\"")));
        // Folded list with multiple ETags and weak prefix.
        assert!(if_match_satisfies(
            "\"other\", W/\"v1,2\", \"third\"",
            Some("\"v1,2\"")
        ));
        assert!(if_match_satisfies("*", Some("W/\"v1\"")));
        assert!(!if_match_satisfies("\"unclosed", Some("\"unclosed")));
    }

    #[tokio::test]
    async fn delete_user_prunes_group_memberships_and_bumps_group_version() {
        let store = InMemoryScimStore::new();
        let u1 = store
            .create_user(ScimUser::new("", "alice@example.com"))
            .await
            .unwrap();
        let u2 = store
            .create_user(ScimUser::new("", "bob@example.com"))
            .await
            .unwrap();
        let mut group = ScimGroup::new("", "Engineering");
        group.members = vec![
            ScimMember {
                value: u1.id.clone(),
                display: Some("Alice".into()),
                reference: None,
            },
            ScimMember {
                value: u2.id.clone(),
                display: Some("Bob".into()),
                reference: None,
            },
        ];
        let created_group = store.create_group(group).await.unwrap();
        let initial_ver = created_group
            .meta
            .as_ref()
            .and_then(|m| m.version.clone())
            .unwrap();

        store.delete_user(&u1.id, None).await.unwrap();

        let updated_group = store.get_group(&created_group.id).await.unwrap();
        assert_eq!(updated_group.members.len(), 1);
        assert_eq!(updated_group.members[0].value, u2.id);
        let new_ver = updated_group
            .meta
            .as_ref()
            .and_then(|m| m.version.clone())
            .unwrap();
        assert_ne!(initial_ver, new_ver);
    }

    #[tokio::test]
    async fn patch_validates_schema_dedups_and_supports_targeted_value_remove() {
        let store = InMemoryScimStore::new();
        let user = store
            .create_user(ScimUser::new("", "carol@example.com"))
            .await
            .unwrap();

        // Missing or wrong PATCH schema fails closed.
        assert!(matches!(
            store
                .patch_user(
                    &user.id,
                    ScimPatchRequest {
                        schemas: vec!["urn:example:wrong".to_string()],
                        operations: vec![],
                    },
                    None,
                )
                .await,
            Err(ScimStoreError::BadRequest {
                scim_type: Some("invalidSyntax"),
                ..
            })
        ));

        // Add duplicate emails and roles -> deduplicated.
        let patched = store
            .patch_user(
                &user.id,
                ScimPatchRequest {
                    schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
                    operations: vec![
                        ScimPatchOp {
                            op: "add".into(),
                            path: Some("emails".into()),
                            value: Some(serde_json::json!([
                                { "value": "carol@example.com", "primary": true },
                                { "value": "CAROL@EXAMPLE.COM", "primary": false },
                                { "value": "carol.alt@example.com", "primary": false }
                            ])),
                        },
                        ScimPatchOp {
                            op: "add".into(),
                            path: Some("roles".into()),
                            value: Some(serde_json::json!([
                                { "value": "admin" },
                                { "value": "admin" },
                                { "value": "editor" }
                            ])),
                        },
                    ],
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(patched.emails.len(), 2);
        assert_eq!(patched.roles.len(), 2);

        // Targeted value-path remove deletes only the matching email/role.
        let after_remove = store
            .patch_user(
                &user.id,
                ScimPatchRequest {
                    schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
                    operations: vec![
                        ScimPatchOp {
                            op: "remove".into(),
                            path: Some("emails[value eq \"carol.alt@example.com\"]".into()),
                            value: None,
                        },
                        ScimPatchOp {
                            op: "remove".into(),
                            path: Some("roles[value eq \"editor\"]".into()),
                            value: None,
                        },
                    ],
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(after_remove.emails.len(), 1);
        assert_eq!(after_remove.emails[0].value, "carol@example.com");
        assert_eq!(after_remove.roles.len(), 1);
        assert_eq!(after_remove.roles[0].value.as_deref(), Some("admin"));

        // Targeted value-path remove on group members removes only the targeted member.
        let mut group = ScimGroup::new("", "Ops");
        group.members = vec![
            ScimMember {
                value: "u-A".into(),
                display: None,
                reference: None,
            },
            ScimMember {
                value: "u-B".into(),
                display: None,
                reference: None,
            },
        ];
        let created_group = store.create_group(group).await.unwrap();
        let after_group_remove = store
            .patch_group(
                &created_group.id,
                ScimPatchRequest {
                    schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
                    operations: vec![ScimPatchOp {
                        op: "remove".into(),
                        path: Some("members[value eq \"u-A\"]".into()),
                        value: None,
                    }],
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(after_group_remove.members.len(), 1);
        assert_eq!(after_group_remove.members[0].value, "u-B");
    }
}
