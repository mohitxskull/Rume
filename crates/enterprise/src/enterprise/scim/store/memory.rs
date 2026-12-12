use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use futures_util::future::BoxFuture;
use rume_foundation::time::{Clock, SystemClock};

use super::super::{
    SCIM_GROUP_SCHEMA, SCIM_USER_SCHEMA, ScimFilter, ScimGroup, ScimListResponse, ScimMeta,
    ScimUser,
};
use super::api::ScimStore;
use super::error::ScimStoreError;
use super::etag::check_expected_version;
use super::patch::{
    apply_group_patch_op, apply_user_patch_op, dedup_members, validate_group_bounds,
    validate_patch_schemas, validate_user_bounds,
};
use super::query::{DEFAULT_LIST_COUNT, ScimListQuery, ScimPatchRequest};

/// Default maximum number of resources held by an [`InMemoryScimStore`].
pub const DEFAULT_SCIM_CAPACITY: usize = 10_000;

/// Process-wide monotonic version source for SCIM ETags.
///
/// This counter is deliberately global and never reset when a resource is deleted: the
/// ETag of a recreated resource is always strictly greater than the ETag of the resource
/// it replaced, closing the ABA window where a stale `If-Match` could match a newer
/// resource that reused an old identifier (`ENT-08`).
static SCIM_VERSION_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_version() -> String {
    let n = SCIM_VERSION_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    format!("W/\"v{n}\"")
}

type ResourceKey = (String, String);

fn resource_key(tenant_id: &str, id: &str) -> ResourceKey {
    (tenant_id.to_string(), id.to_string())
}

#[derive(Debug, Default)]
struct StoreInner {
    users: HashMap<ResourceKey, ScimUser>,
    groups: HashMap<ResourceKey, ScimGroup>,
}

/// Thread-safe, tenant-isolated in-memory [`ScimStore`] for testing and embedded provisioning.
#[derive(Debug, Clone)]
pub struct InMemoryScimStore {
    inner: Arc<RwLock<StoreInner>>,
    capacity: usize,
    clock: Arc<dyn Clock>,
}

impl Default for InMemoryScimStore {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_SCIM_CAPACITY)
    }
}

impl InMemoryScimStore {
    /// Creates an empty in-memory SCIM store with the default capacity.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty in-memory SCIM store with an explicit resource capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Arc::new(RwLock::new(StoreInner::default())),
            capacity,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` for resource `meta` timestamps.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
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
    clock: &dyn Clock,
    resource_type: &str,
    id: &str,
    created: Option<&str>,
    version: String,
) -> Option<ScimMeta> {
    let now = clock.now().to_rfc3339();
    Some(ScimMeta {
        resource_type: resource_type.to_string(),
        created: Some(created.unwrap_or(&now).to_string()),
        last_modified: Some(now),
        location: Some(format!("/scim/v2/{resource_type}s/{id}")),
        version: Some(version),
    })
}

impl ScimStore for InMemoryScimStore {
    fn create_user<'a>(
        &'a self,
        tenant_id: &'a str,
        mut user: ScimUser,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;

            if inner.users.len() + inner.groups.len() >= self.capacity {
                return Err(ScimStoreError::Conflict {
                    detail: "SCIM store capacity exceeded".into(),
                });
            }

            user.user_name = user.user_name.trim().to_string();
            if user.user_name.is_empty() {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "userName cannot be empty".into(),
                });
            }
            // Server-assigned identifiers and metadata: client input is always ignored.
            user.id = rume_foundation::id::uuid_v4().to_string();
            if user.schemas.is_empty() {
                user.schemas.push(SCIM_USER_SCHEMA.to_string());
            }
            validate_user_bounds(&user)?;
            if inner.users.iter().any(|((t, _), u)| {
                t.as_str() == tenant_id && u.user_name.eq_ignore_ascii_case(&user.user_name)
            }) {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with userName '{}' already exists", user.user_name),
                });
            }
            user.meta = stamp_meta(&*self.clock, "User", &user.id, None, next_version());
            inner
                .users
                .insert(resource_key(tenant_id, &user.id), user.clone());
            Ok(user)
        })
    }

    fn get_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        let key = resource_key(tenant_id, id);
        Box::pin(async move {
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            inner
                .users
                .get(&key)
                .cloned()
                .ok_or(ScimStoreError::NotFound {
                    resource_type: "User",
                    id: key.1,
                })
        })
    }

    fn replace_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        mut user: ScimUser,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        let key = resource_key(tenant_id, id);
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
                .get(&key)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "User",
                    id: key.1.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            let created = existing.meta.as_ref().and_then(|m| m.created.clone());
            if inner.users.iter().any(|((t, k), u)| {
                t.as_str() == tenant_id
                    && k != &key.1
                    && u.user_name.eq_ignore_ascii_case(&user.user_name)
            }) {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with userName '{}' already exists", user.user_name),
                });
            }
            user.id = key.1.clone();
            if user.schemas.is_empty() {
                user.schemas.push(SCIM_USER_SCHEMA.to_string());
            }
            validate_user_bounds(&user)?;
            user.meta = stamp_meta(
                &*self.clock,
                "User",
                &key.1,
                created.as_deref(),
                next_version(),
            );
            inner.users.insert(key, user.clone());
            Ok(user)
        })
    }

    fn patch_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimUser, ScimStoreError>> {
        let key = resource_key(tenant_id, id);
        Box::pin(async move {
            validate_patch_schemas(&patch.schemas)?;
            patch.validate()?;
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut user =
                inner
                    .users
                    .get(&key)
                    .cloned()
                    .ok_or_else(|| ScimStoreError::NotFound {
                        resource_type: "User",
                        id: key.1.clone(),
                    })?;
            check_expected_version(
                expected_version,
                user.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            for op in &patch.operations {
                apply_user_patch_op(&mut user, op)?;
            }
            validate_user_bounds(&user)?;
            if inner.users.iter().any(|((t, k), u)| {
                t.as_str() == tenant_id
                    && k != &key.1
                    && u.user_name.eq_ignore_ascii_case(&user.user_name)
            }) {
                return Err(ScimStoreError::Conflict {
                    detail: format!("User with userName '{}' already exists", user.user_name),
                });
            }
            let created = user.meta.as_ref().and_then(|m| m.created.clone());
            user.meta = stamp_meta(
                &*self.clock,
                "User",
                &key.1,
                created.as_deref(),
                next_version(),
            );
            inner.users.insert(key, user.clone());
            Ok(user)
        })
    }

    fn delete_user<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        let key = resource_key(tenant_id, id);
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let existing = inner
                .users
                .get(&key)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "User",
                    id: key.1.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            inner.users.remove(&key);
            let mut affected_groups = Vec::new();
            for ((t, group_id), group) in &mut inner.groups {
                if t.as_str() != tenant_id {
                    continue;
                }
                let before = group.members.len();
                group.members.retain(|m| m.value != key.1);
                if group.members.len() != before {
                    affected_groups.push(group_id.clone());
                }
            }
            for group_id in affected_groups {
                let group_key = resource_key(tenant_id, &group_id);
                if let Some(group) = inner.groups.get_mut(&group_key) {
                    let created = group.meta.as_ref().and_then(|m| m.created.clone());
                    group.meta = stamp_meta(
                        &*self.clock,
                        "Group",
                        &group_id,
                        created.as_deref(),
                        next_version(),
                    );
                }
            }
            Ok(())
        })
    }

    fn list_users<'a>(
        &'a self,
        tenant_id: &'a str,
        query: ScimListQuery,
    ) -> BoxFuture<'a, Result<ScimListResponse<ScimUser>, ScimStoreError>> {
        Box::pin(async move {
            query.validate()?;
            let parsed = parse_optional_filter(query.filter.as_deref())?;
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut matched: Vec<ScimUser> = inner
                .users
                .iter()
                .filter(|((t, _), _)| t.as_str() == tenant_id)
                .map(|(_, u)| u)
                .filter(|u| parsed.as_ref().is_none_or(|f| f.matches_user(u)))
                .cloned()
                .collect();
            matched.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(paginate(matched, &query))
        })
    }

    fn create_group<'a>(
        &'a self,
        tenant_id: &'a str,
        mut group: ScimGroup,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;

            if inner.users.len() + inner.groups.len() >= self.capacity {
                return Err(ScimStoreError::Conflict {
                    detail: "SCIM store capacity exceeded".into(),
                });
            }

            group.display_name = group.display_name.trim().to_string();
            if group.display_name.is_empty() {
                return Err(ScimStoreError::BadRequest {
                    scim_type: Some("invalidValue"),
                    detail: "displayName cannot be empty".into(),
                });
            }
            // Server-assigned identifiers and metadata: client input is always ignored.
            group.id = rume_foundation::id::uuid_v4().to_string();
            if group.schemas.is_empty() {
                group.schemas.push(SCIM_GROUP_SCHEMA.to_string());
            }
            group.members = dedup_members(group.members);
            validate_group_bounds(&group)?;
            if inner.groups.iter().any(|((t, _), g)| {
                t.as_str() == tenant_id && g.display_name.eq_ignore_ascii_case(&group.display_name)
            }) {
                return Err(ScimStoreError::Conflict {
                    detail: format!(
                        "Group with displayName '{}' already exists",
                        group.display_name
                    ),
                });
            }
            group.meta = stamp_meta(&*self.clock, "Group", &group.id, None, next_version());
            inner
                .groups
                .insert(resource_key(tenant_id, &group.id), group.clone());
            Ok(group)
        })
    }

    fn get_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        let key = resource_key(tenant_id, id);
        Box::pin(async move {
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            inner
                .groups
                .get(&key)
                .cloned()
                .ok_or(ScimStoreError::NotFound {
                    resource_type: "Group",
                    id: key.1,
                })
        })
    }

    fn replace_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        mut group: ScimGroup,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        let key = resource_key(tenant_id, id);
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
                .get(&key)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "Group",
                    id: key.1.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            let created = existing.meta.as_ref().and_then(|m| m.created.clone());
            if inner.groups.iter().any(|((t, k), g)| {
                t.as_str() == tenant_id
                    && k != &key.1
                    && g.display_name.eq_ignore_ascii_case(&group.display_name)
            }) {
                return Err(ScimStoreError::Conflict {
                    detail: format!(
                        "Group with displayName '{}' already exists",
                        group.display_name
                    ),
                });
            }
            group.id = key.1.clone();
            if group.schemas.is_empty() {
                group.schemas.push(SCIM_GROUP_SCHEMA.to_string());
            }
            group.members = dedup_members(group.members);
            validate_group_bounds(&group)?;
            group.meta = stamp_meta(
                &*self.clock,
                "Group",
                &key.1,
                created.as_deref(),
                next_version(),
            );
            inner.groups.insert(key, group.clone());
            Ok(group)
        })
    }

    fn patch_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        patch: ScimPatchRequest,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<ScimGroup, ScimStoreError>> {
        let key = resource_key(tenant_id, id);
        Box::pin(async move {
            validate_patch_schemas(&patch.schemas)?;
            patch.validate()?;
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut group =
                inner
                    .groups
                    .get(&key)
                    .cloned()
                    .ok_or_else(|| ScimStoreError::NotFound {
                        resource_type: "Group",
                        id: key.1.clone(),
                    })?;
            check_expected_version(
                expected_version,
                group.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            for op in &patch.operations {
                apply_group_patch_op(&mut group, op)?;
            }
            validate_group_bounds(&group)?;
            if inner.groups.iter().any(|((t, k), g)| {
                t.as_str() == tenant_id
                    && k != &key.1
                    && g.display_name.eq_ignore_ascii_case(&group.display_name)
            }) {
                return Err(ScimStoreError::Conflict {
                    detail: format!(
                        "Group with displayName '{}' already exists",
                        group.display_name
                    ),
                });
            }
            let created = group.meta.as_ref().and_then(|m| m.created.clone());
            group.meta = stamp_meta(
                &*self.clock,
                "Group",
                &key.1,
                created.as_deref(),
                next_version(),
            );
            inner.groups.insert(key, group.clone());
            Ok(group)
        })
    }

    fn delete_group<'a>(
        &'a self,
        tenant_id: &'a str,
        id: &'a str,
        expected_version: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ScimStoreError>> {
        let key = resource_key(tenant_id, id);
        Box::pin(async move {
            let mut inner = self
                .inner
                .write()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let existing = inner
                .groups
                .get(&key)
                .ok_or_else(|| ScimStoreError::NotFound {
                    resource_type: "Group",
                    id: key.1.clone(),
                })?;
            check_expected_version(
                expected_version,
                existing.meta.as_ref().and_then(|m| m.version.as_deref()),
            )?;
            inner.groups.remove(&key);
            Ok(())
        })
    }

    fn list_groups<'a>(
        &'a self,
        tenant_id: &'a str,
        query: ScimListQuery,
    ) -> BoxFuture<'a, Result<ScimListResponse<ScimGroup>, ScimStoreError>> {
        Box::pin(async move {
            query.validate()?;
            let parsed = parse_optional_filter(query.filter.as_deref())?;
            let inner = self
                .inner
                .read()
                .map_err(|e| ScimStoreError::Internal(e.to_string()))?;
            let mut matched: Vec<ScimGroup> = inner
                .groups
                .iter()
                .filter(|((t, _), _)| t.as_str() == tenant_id)
                .map(|(_, g)| g)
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
    use super::super::query::{MAX_LIST_COUNT, MAX_PATCH_OPERATIONS};
    use super::*;
    use crate::enterprise::scim::{SCIM_PATCH_SCHEMA, ScimMember, ScimPatchOp};

    const TENANT: &str = "tenant-a";

    fn version_number(etag: &str) -> u64 {
        etag.trim()
            .trim_start_matches("W/\"v")
            .trim_end_matches('"')
            .parse()
            .expect("version etag must be W/\"v<n>\"")
    }

    #[tokio::test]
    async fn scim_store_cleans_versions_validates_names_patches_nested_and_dedups_members() {
        let store = InMemoryScimStore::new();

        // Empty userName / displayName rejected on create
        assert!(matches!(
            store.create_user(TENANT, ScimUser::new("", "   ")).await,
            Err(ScimStoreError::BadRequest { .. })
        ));
        assert!(matches!(
            store.create_group(TENANT, ScimGroup::new("", "")).await,
            Err(ScimStoreError::BadRequest { .. })
        ));

        let user = store
            .create_user(TENANT, ScimUser::new("", "alice"))
            .await
            .unwrap();
        // Empty userName rejected on replace
        assert!(matches!(
            store
                .replace_user(TENANT, &user.id, ScimUser::new(&user.id, ""), None)
                .await,
            Err(ScimStoreError::BadRequest { .. })
        ));

        // Nested object traversal in pathless PATCH
        let patched = store
            .patch_user(
                TENANT,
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
            store.delete_user(TENANT, &user.id, Some("W/\"v0\"")).await,
            Err(ScimStoreError::PreconditionFailed { .. })
        ));

        // Delete removes the resource
        let current_ver = patched
            .meta
            .as_ref()
            .and_then(|m| m.version.as_deref())
            .unwrap();
        store
            .delete_user(TENANT, &user.id, Some(current_ver))
            .await
            .unwrap();
        assert!(matches!(
            store.get_user(TENANT, &user.id).await,
            Err(ScimStoreError::NotFound { .. })
        ));

        // Group member deduplication on `add` PATCH
        let group = store
            .create_group(TENANT, ScimGroup::new("", "Eng"))
            .await
            .unwrap();
        assert!(matches!(
            store
                .replace_group(TENANT, &group.id, ScimGroup::new(&group.id, "  "), None)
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
            .patch_group(TENANT, &group.id, add_member(), None)
            .await
            .unwrap();
        let g2 = store
            .patch_group(TENANT, &group.id, add_member(), None)
            .await
            .unwrap();
        assert_eq!(g1.members.len(), 1);
        assert_eq!(g2.members.len(), 1);

        store.delete_group(TENANT, &group.id, None).await.unwrap();
    }

    #[tokio::test]
    async fn meta_timestamps_come_from_the_injected_clock() {
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(
            chrono::DateTime::from_timestamp(1_000, 0).expect("instant"),
        ));
        let store = InMemoryScimStore::new().with_clock(clock.clone());

        let user = store
            .create_user(TENANT, ScimUser::new("", "alice"))
            .await
            .expect("create");
        let created = clock.now().to_rfc3339();
        let meta = user.meta.expect("meta");
        assert_eq!(meta.created.as_deref(), Some(created.as_str()));
        assert_eq!(meta.last_modified.as_deref(), Some(created.as_str()));

        clock.advance(std::time::Duration::from_secs(5));
        let replaced = store
            .replace_user(TENANT, &user.id, ScimUser::new(&user.id, "alice"), None)
            .await
            .expect("replace");
        let meta = replaced.meta.expect("meta");
        assert_eq!(
            meta.created.as_deref(),
            Some(created.as_str()),
            "created must be preserved"
        );
        let modified = clock.now().to_rfc3339();
        assert_eq!(meta.last_modified.as_deref(), Some(modified.as_str()));
    }

    #[tokio::test]
    async fn delete_user_prunes_group_memberships_and_bumps_group_version() {
        let store = InMemoryScimStore::new();
        let u1 = store
            .create_user(TENANT, ScimUser::new("", "alice@example.com"))
            .await
            .unwrap();
        let u2 = store
            .create_user(TENANT, ScimUser::new("", "bob@example.com"))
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
        let created_group = store.create_group(TENANT, group).await.unwrap();
        let initial_ver = created_group
            .meta
            .as_ref()
            .and_then(|m| m.version.clone())
            .unwrap();

        store.delete_user(TENANT, &u1.id, None).await.unwrap();

        let updated_group = store.get_group(TENANT, &created_group.id).await.unwrap();
        assert_eq!(updated_group.members.len(), 1);
        assert_eq!(updated_group.members[0].value, u2.id);
        let new_ver = updated_group
            .meta
            .as_ref()
            .and_then(|m| m.version.clone())
            .unwrap();
        assert!(version_number(&new_ver) > version_number(&initial_ver));
    }

    #[tokio::test]
    async fn patch_validates_schema_dedups_and_supports_targeted_value_remove() {
        let store = InMemoryScimStore::new();
        let user = store
            .create_user(TENANT, ScimUser::new("", "carol@example.com"))
            .await
            .unwrap();

        // Missing or wrong PATCH schema fails closed.
        assert!(matches!(
            store
                .patch_user(
                    TENANT,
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
                TENANT,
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
                TENANT,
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
        let created_group = store.create_group(TENANT, group).await.unwrap();
        let after_group_remove = store
            .patch_group(
                TENANT,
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

    #[tokio::test]
    async fn resources_are_isolated_per_tenant_and_ids_are_server_assigned() {
        let store = InMemoryScimStore::new();
        let client_meta = ScimMeta {
            resource_type: "Hacker".into(),
            version: Some("W/\"v999999\"".into()),
            ..ScimMeta::default()
        };
        let mut payload = ScimUser::new("client-chosen-id", "dave");
        payload.meta = Some(client_meta);

        let created = store.create_user("tenant-a", payload).await.unwrap();
        assert_ne!(created.id, "client-chosen-id");
        let meta = created.meta.as_ref().unwrap();
        assert_eq!(meta.resource_type, "User");
        assert!(meta.created.is_some());
        assert!(meta.last_modified.is_some());
        assert!(
            meta.version
                .as_deref()
                .is_some_and(|v| v.starts_with("W/\"v"))
        );
        assert_ne!(meta.version.as_deref(), Some("W/\"v999999\""));

        // Another tenant cannot read, replace, patch or delete the resource.
        assert!(matches!(
            store.get_user("tenant-b", &created.id).await,
            Err(ScimStoreError::NotFound { .. })
        ));
        assert!(matches!(
            store
                .replace_user("tenant-b", &created.id, ScimUser::new("", "dave"), None)
                .await,
            Err(ScimStoreError::NotFound { .. })
        ));
        assert!(matches!(
            store
                .patch_user(
                    "tenant-b",
                    &created.id,
                    ScimPatchRequest {
                        schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
                        operations: vec![],
                    },
                    None,
                )
                .await,
            Err(ScimStoreError::NotFound { .. })
        ));
        assert!(matches!(
            store.delete_user("tenant-b", &created.id, None).await,
            Err(ScimStoreError::NotFound { .. })
        ));

        // Listing is tenant-scoped as well.
        let list = store
            .list_users("tenant-b", ScimListQuery::default())
            .await
            .unwrap();
        assert_eq!(list.total_results, 0);
    }

    #[tokio::test]
    async fn recreated_resource_has_strictly_greater_etag_and_old_if_match_fails() {
        let store = InMemoryScimStore::new();
        let first = store
            .create_user(TENANT, ScimUser::new("", "erin"))
            .await
            .unwrap();
        let first_etag = first.meta.as_ref().unwrap().version.clone().unwrap();
        store.delete_user(TENANT, &first.id, None).await.unwrap();

        let second = store
            .create_user(TENANT, ScimUser::new("", "erin"))
            .await
            .unwrap();
        let second_etag = second.meta.as_ref().unwrap().version.clone().unwrap();
        assert!(version_number(&second_etag) > version_number(&first_etag));

        // A stale If-Match from the deleted incarnation must not authorize the new one.
        assert!(matches!(
            store
                .replace_user(
                    TENANT,
                    &second.id,
                    ScimUser::new("", "erin"),
                    Some(&first_etag)
                )
                .await,
            Err(ScimStoreError::PreconditionFailed { .. })
        ));
    }

    #[tokio::test]
    async fn oversized_count_and_patch_operations_are_rejected() {
        let store = InMemoryScimStore::new();
        assert!(matches!(
            store
                .list_users(
                    TENANT,
                    ScimListQuery {
                        count: Some(MAX_LIST_COUNT + 1),
                        ..ScimListQuery::default()
                    }
                )
                .await,
            Err(ScimStoreError::BadRequest { .. })
        ));

        let user = store
            .create_user(TENANT, ScimUser::new("", "frank"))
            .await
            .unwrap();
        let operations = (0..=MAX_PATCH_OPERATIONS)
            .map(|_| ScimPatchOp {
                op: "replace".into(),
                path: Some("active".into()),
                value: Some(serde_json::json!(true)),
            })
            .collect();
        assert!(matches!(
            store
                .patch_user(
                    TENANT,
                    &user.id,
                    ScimPatchRequest {
                        schemas: vec![SCIM_PATCH_SCHEMA.to_string()],
                        operations,
                    },
                    None,
                )
                .await,
            Err(ScimStoreError::BadRequest { .. })
        ));
    }

    #[tokio::test]
    async fn capacity_is_enforced() {
        let store = InMemoryScimStore::with_capacity(1);
        store
            .create_user(TENANT, ScimUser::new("", "gina"))
            .await
            .unwrap();
        assert!(matches!(
            store.create_user(TENANT, ScimUser::new("", "hank")).await,
            Err(ScimStoreError::Conflict { .. })
        ));
    }
}
