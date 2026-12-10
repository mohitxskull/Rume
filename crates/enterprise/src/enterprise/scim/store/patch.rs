use std::collections::HashSet;

use super::super::{
    SCIM_PATCH_SCHEMA, ScimEmail, ScimGroup, ScimMember, ScimName, ScimRole, ScimUser,
};
use super::error::ScimStoreError;
use super::query::{MAX_MULTI_VALUED, ScimPatchOp};

pub(super) fn validate_user_bounds(user: &ScimUser) -> Result<(), ScimStoreError> {
    if user.emails.len() > MAX_MULTI_VALUED || user.roles.len() > MAX_MULTI_VALUED {
        return Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidValue"),
            detail: format!("multi-valued attribute exceeds {MAX_MULTI_VALUED} entries"),
        });
    }
    Ok(())
}

pub(super) fn validate_group_bounds(group: &ScimGroup) -> Result<(), ScimStoreError> {
    if group.members.len() > MAX_MULTI_VALUED {
        return Err(ScimStoreError::BadRequest {
            scim_type: Some("invalidValue"),
            detail: format!("members exceeds {MAX_MULTI_VALUED} entries"),
        });
    }
    Ok(())
}

pub(super) fn validate_patch_schemas(schemas: &[String]) -> Result<(), ScimStoreError> {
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

pub(super) fn apply_user_patch_op(
    user: &mut ScimUser,
    op: &ScimPatchOp,
) -> Result<(), ScimStoreError> {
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
                    let mut seen: HashSet<String> = user
                        .emails
                        .iter()
                        .map(|existing| existing.value.to_ascii_lowercase())
                        .collect();
                    for email in emails {
                        if seen.insert(email.value.to_ascii_lowercase()) {
                            user.emails.push(email);
                        }
                    }
                    validate_user_bounds(user)?;
                } else {
                    user.emails = emails;
                    validate_user_bounds(user)?;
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
                    let mut seen: HashSet<Option<String>> = user
                        .roles
                        .iter()
                        .map(|existing| existing.value.clone())
                        .collect();
                    for role in roles {
                        if seen.insert(role.value.clone()) {
                            user.roles.push(role);
                        }
                    }
                    validate_user_bounds(user)?;
                } else {
                    user.roles = roles;
                    validate_user_bounds(user)?;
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

pub(super) fn apply_group_patch_op(
    group: &mut ScimGroup,
    op: &ScimPatchOp,
) -> Result<(), ScimStoreError> {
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
                    let mut seen: HashSet<String> = group
                        .members
                        .iter()
                        .map(|existing| existing.value.clone())
                        .collect();
                    for member in members {
                        if seen.insert(member.value.clone()) {
                            group.members.push(member);
                        }
                    }
                    validate_group_bounds(group)?;
                } else {
                    group.members = dedup_members(members);
                    validate_group_bounds(group)?;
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

pub(super) fn dedup_members(members: Vec<ScimMember>) -> Vec<ScimMember> {
    let mut seen: HashSet<String> = HashSet::with_capacity(members.len());
    members
        .into_iter()
        .filter(|member| seen.insert(member.value.clone()))
        .collect()
}
