use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use futures_util::future::BoxFuture;

use super::super::{
    SCIM_GROUP_SCHEMA, SCIM_USER_SCHEMA, ScimFilter, ScimGroup, ScimListResponse, ScimMeta,
    ScimUser,
};
use super::api::ScimStore;
use super::error::ScimStoreError;
use super::etag::check_expected_version;
use super::patch::{
    apply_group_patch_op, apply_user_patch_op, dedup_members, validate_patch_schemas,
};
use super::query::{DEFAULT_LIST_COUNT, ScimListQuery, ScimPatchRequest};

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
                user.id = rume_foundation::id::uuid_v4().to_string();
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
                group.id = rume_foundation::id::uuid_v4().to_string();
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
    use crate::enterprise::scim::{SCIM_PATCH_SCHEMA, ScimMember, ScimPatchOp};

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
