//! Dynamic tenant-scoped RBAC and ABAC authorization.
//!
//! The SQL-backed store, ABAC combinators, and Tower policy layer live in
//! focused submodules and are re-exported here.

use std::collections::{BTreeSet, HashMap};

use tokio::sync::RwLock;

use crate::auth::error::AuthError;
use crate::auth::session::BoxFuture;

mod abac;
mod layer;
mod sql_store;

pub use abac::{AbacContext, AbacPolicy, AllOfPolicy, AnyOfPolicy};
pub use layer::{DynamicPolicyLayer, DynamicPolicyService, RequireDynamicPermission};
pub use sql_store::SqlRoleStore;

/// A role definition with optional tenant scope and granted permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    /// Unique role ID.
    pub id: String,
    /// Optional tenant scope (`None` for global roles).
    pub tenant_id: Option<String>,
    /// Role name.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// Permissions granted to this role.
    pub permissions: Vec<String>,
}

/// Async storage interface for dynamic roles and user-role assignments.
pub trait RoleStore: Send + Sync + 'static {
    /// Creates a new role.
    fn create_role<'a>(&'a self, role: &'a Role) -> BoxFuture<'a, Result<(), AuthError>>;

    /// Deletes a role by ID.
    fn delete_role<'a>(&'a self, role_id: &'a str) -> BoxFuture<'a, Result<bool, AuthError>>;

    /// Grants `permission` to `role_id`.
    fn grant_permission<'a>(
        &'a self,
        role_id: &'a str,
        permission: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>>;

    /// Revokes `permission` from `role_id`.
    fn revoke_permission<'a>(
        &'a self,
        role_id: &'a str,
        permission: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>>;

    /// Assigns `role_id` to `user_id` within `tenant_id` (or global if `None`).
    fn assign_role<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
        role_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>>;

    /// Unassigns `role_id` from `user_id` within `tenant_id`.
    fn unassign_role<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
        role_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>>;

    /// Computes effective permissions for `user_id` in `tenant_id` (including global roles).
    fn effective_permissions<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<BTreeSet<String>, AuthError>>;

    /// Lists role IDs assigned to `user_id` in `tenant_id`.
    fn user_roles<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<String>, AuthError>>;
}

fn to_sql_tenant(tenant_id: Option<&str>) -> Result<&str, AuthError> {
    match tenant_id {
        None => Ok(""),
        Some("") => Err(AuthError::InvalidCredentials(
            "tenant_id cannot be empty".into(),
        )),
        Some(t) => Ok(t),
    }
}

#[derive(Debug, Default)]
struct InMemoryRoleState {
    roles: HashMap<String, Role>,
    role_permissions: HashMap<String, BTreeSet<String>>,
    user_roles: HashMap<(String, String), BTreeSet<String>>,
}

/// In-memory [`RoleStore`] for tests and single-node setups.
#[derive(Debug, Default)]
pub struct InMemoryRoleStore {
    state: RwLock<InMemoryRoleState>,
}

impl InMemoryRoleStore {
    /// Creates an empty in-memory role store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl RoleStore for InMemoryRoleStore {
    fn create_role<'a>(&'a self, role: &'a Role) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            to_sql_tenant(role.tenant_id.as_deref())?;
            let mut guard = self.state.write().await;
            if guard.roles.contains_key(&role.id) {
                return Err(AuthError::ProviderError(format!(
                    "role '{}' already exists",
                    role.id
                )));
            }
            guard.roles.insert(role.id.clone(), role.clone());
            guard
                .role_permissions
                .insert(role.id.clone(), role.permissions.iter().cloned().collect());
            Ok(())
        })
    }

    fn delete_role<'a>(&'a self, role_id: &'a str) -> BoxFuture<'a, Result<bool, AuthError>> {
        Box::pin(async move {
            let mut guard = self.state.write().await;
            let existed = guard.roles.remove(role_id).is_some();
            if existed {
                guard.role_permissions.remove(role_id);
                for roles in guard.user_roles.values_mut() {
                    roles.remove(role_id);
                }
            }
            Ok(existed)
        })
    }

    fn grant_permission<'a>(
        &'a self,
        role_id: &'a str,
        permission: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let mut guard = self.state.write().await;
            if !guard.roles.contains_key(role_id) {
                return Err(AuthError::ProviderError(format!(
                    "role '{role_id}' not found"
                )));
            }
            guard
                .role_permissions
                .entry(role_id.to_string())
                .or_default()
                .insert(permission.to_string());
            Ok(())
        })
    }

    fn revoke_permission<'a>(
        &'a self,
        role_id: &'a str,
        permission: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let mut guard = self.state.write().await;
            if let Some(perms) = guard.role_permissions.get_mut(role_id) {
                perms.remove(permission);
            }
            Ok(())
        })
    }

    fn assign_role<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
        role_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let tenant = to_sql_tenant(tenant_id)?.to_string();
            let mut guard = self.state.write().await;
            let Some(role) = guard.roles.get(role_id) else {
                return Err(AuthError::ProviderError(format!(
                    "role '{role_id}' not found"
                )));
            };
            if role.tenant_id.is_some() && role.tenant_id.as_deref() != tenant_id {
                return Err(AuthError::Forbidden);
            }
            guard
                .user_roles
                .entry((user_id.to_string(), tenant))
                .or_default()
                .insert(role_id.to_string());
            Ok(())
        })
    }

    fn unassign_role<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
        role_id: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let tenant = to_sql_tenant(tenant_id)?.to_string();
            let mut guard = self.state.write().await;
            if let Some(roles) = guard.user_roles.get_mut(&(user_id.to_string(), tenant)) {
                roles.remove(role_id);
            }
            Ok(())
        })
    }

    fn effective_permissions<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<BTreeSet<String>, AuthError>> {
        Box::pin(async move {
            let role_ids = self.user_roles(user_id, tenant_id).await?;
            let guard = self.state.read().await;
            let mut perms = BTreeSet::new();
            for role_id in role_ids {
                if let Some(role_perms) = guard.role_permissions.get(&role_id) {
                    perms.extend(role_perms.iter().cloned());
                }
            }
            Ok(perms)
        })
    }

    fn user_roles<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<String>, AuthError>> {
        Box::pin(async move {
            let tenant = to_sql_tenant(tenant_id)?;
            let guard = self.state.read().await;
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for scope in [tenant, ""] {
                if let Some(ids) = guard
                    .user_roles
                    .get(&(user_id.to_string(), scope.to_string()))
                {
                    for id in ids {
                        let role_allowed = guard.roles.get(id).is_some_and(|role| {
                            role.tenant_id.is_none() || role.tenant_id.as_deref() == Some(scope)
                        });
                        if role_allowed && seen.insert(id.clone()) {
                            out.push(id.clone());
                        }
                    }
                }
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_memory_role_store_rejects_cross_tenant_role_assignment_and_filters_permissions() {
        // 1. InMemoryRoleStore
        let mem = InMemoryRoleStore::new();
        mem.create_role(&Role {
            id: "role-a".into(),
            tenant_id: Some("tenant-a".into()),
            name: "admin-a".into(),
            description: String::new(),
            permissions: vec!["a:secret".into()],
        })
        .await
        .unwrap();
        mem.create_role(&Role {
            id: "role-global".into(),
            tenant_id: None,
            name: "global".into(),
            description: String::new(),
            permissions: vec!["global:read".into()],
        })
        .await
        .unwrap();

        // Cross-tenant assignment (tenant-a role into tenant-b) must fail.
        assert_eq!(
            mem.assign_role("user-1", Some("tenant-b"), "role-a").await,
            Err(AuthError::Forbidden)
        );
        // Assigning tenant-scoped role globally must fail.
        assert_eq!(
            mem.assign_role("user-1", None, "role-a").await,
            Err(AuthError::Forbidden)
        );
        // Same-tenant and global role assignments succeed.
        mem.assign_role("user-1", Some("tenant-a"), "role-a")
            .await
            .unwrap();
        mem.assign_role("user-1", Some("tenant-b"), "role-global")
            .await
            .unwrap();
        assert_eq!(
            mem.effective_permissions("user-1", Some("tenant-b"))
                .await
                .unwrap(),
            BTreeSet::from(["global:read".to_string()])
        );
    }
}
