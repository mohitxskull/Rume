//! SQL-backed [`RoleStore`] implementation.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::sql;
use rume_data::persistence::{DatabaseBackend, DatabaseTransaction, DbValue, DialectAssets};

use crate::auth::error::AuthError;
use crate::auth::session::BoxFuture;

use super::{Role, RoleStore, to_sql_tenant};

const PG_ROLE_TENANT_LOOKUP: &str = include_str!("../../../sql/postgres/role_tenant_lookup.sql");
const ROLE_TENANT_LOOKUP: &str = include_str!("../../../sql/common/role_tenant_lookup.sql");

/// Every RBAC statement, one set per dialect.
#[derive(Clone, Copy)]
struct RbacSql {
    auth_role_insert: &'static str,
    auth_role_grant_permission: &'static str,
    auth_role_delete: &'static str,
    auth_role_revoke_permission: &'static str,
    auth_user_role_assign: &'static str,
    auth_user_role_unassign: &'static str,
    auth_user_effective_permissions: &'static str,
    auth_user_roles_list: &'static str,
    role_tenant_lookup: &'static str,
}

static RBAC_SQL: DialectAssets<RbacSql> = DialectAssets::new(
    RbacSql {
        auth_role_insert: sql::PG_AUTH_ROLE_INSERT,
        auth_role_grant_permission: sql::PG_AUTH_ROLE_GRANT_PERMISSION,
        auth_role_delete: sql::PG_AUTH_ROLE_DELETE,
        auth_role_revoke_permission: sql::PG_AUTH_ROLE_REVOKE_PERMISSION,
        auth_user_role_assign: sql::PG_AUTH_USER_ROLE_ASSIGN,
        auth_user_role_unassign: sql::PG_AUTH_USER_ROLE_UNASSIGN,
        auth_user_effective_permissions: sql::PG_AUTH_USER_EFFECTIVE_PERMISSIONS,
        auth_user_roles_list: sql::PG_AUTH_USER_ROLES_LIST,
        role_tenant_lookup: PG_ROLE_TENANT_LOOKUP,
    },
    RbacSql {
        auth_role_insert: sql::MYSQL_AUTH_ROLE_INSERT,
        auth_role_grant_permission: sql::MYSQL_AUTH_ROLE_GRANT_PERMISSION,
        auth_role_delete: sql::MYSQL_AUTH_ROLE_DELETE,
        auth_role_revoke_permission: sql::MYSQL_AUTH_ROLE_REVOKE_PERMISSION,
        auth_user_role_assign: sql::MYSQL_AUTH_USER_ROLE_ASSIGN,
        auth_user_role_unassign: sql::MYSQL_AUTH_USER_ROLE_UNASSIGN,
        auth_user_effective_permissions: sql::MYSQL_AUTH_USER_EFFECTIVE_PERMISSIONS,
        auth_user_roles_list: sql::MYSQL_AUTH_USER_ROLES_LIST,
        role_tenant_lookup: ROLE_TENANT_LOOKUP,
    },
    RbacSql {
        auth_role_insert: sql::SQLITE_AUTH_ROLE_INSERT,
        auth_role_grant_permission: sql::SQLITE_AUTH_ROLE_GRANT_PERMISSION,
        auth_role_delete: sql::SQLITE_AUTH_ROLE_DELETE,
        auth_role_revoke_permission: sql::SQLITE_AUTH_ROLE_REVOKE_PERMISSION,
        auth_user_role_assign: sql::SQLITE_AUTH_USER_ROLE_ASSIGN,
        auth_user_role_unassign: sql::SQLITE_AUTH_USER_ROLE_UNASSIGN,
        auth_user_effective_permissions: sql::SQLITE_AUTH_USER_EFFECTIVE_PERMISSIONS,
        auth_user_roles_list: sql::SQLITE_AUTH_USER_ROLES_LIST,
        role_tenant_lookup: ROLE_TENANT_LOOKUP,
    },
);

/// SQL-backed [`RoleStore`] using `rume-data` queries.
#[derive(Debug, Clone)]
pub struct SqlRoleStore<B: DatabaseBackend> {
    backend: Arc<B>,
}

impl<B: DatabaseBackend> SqlRoleStore<B> {
    /// Creates a new [`SqlRoleStore`] backed by `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }
}

impl<B: DatabaseBackend> RoleStore for SqlRoleStore<B> {
    fn create_role<'a>(&'a self, role: &'a Role) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let tenant_sql = to_sql_tenant(role.tenant_id.as_deref())?;
            let dialect = self.backend.dialect();
            let tx = self
                .backend
                .begin_immediate_transaction()
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            let insert_stmt = RBAC_SQL.for_dialect(dialect).auth_role_insert;
            tx.execute_params(
                insert_stmt,
                &[
                    DbValue::from(role.id.as_str()),
                    DbValue::from(tenant_sql),
                    DbValue::from(role.name.as_str()),
                    DbValue::from(role.description.as_str()),
                ],
            )
            .await
            .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            let grant_stmt = RBAC_SQL.for_dialect(dialect).auth_role_grant_permission;
            for perm in &role.permissions {
                tx.execute_params(
                    grant_stmt,
                    &[
                        DbValue::from(role.id.as_str()),
                        DbValue::from(perm.as_str()),
                    ],
                )
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            }

            tx.commit()
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(())
        })
    }

    fn delete_role<'a>(&'a self, role_id: &'a str) -> BoxFuture<'a, Result<bool, AuthError>> {
        Box::pin(async move {
            let stmt = RBAC_SQL
                .for_dialect(self.backend.dialect())
                .auth_role_delete;
            let affected = self
                .backend
                .execute_params(stmt, &[DbValue::from(role_id)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(affected > 0)
        })
    }

    fn grant_permission<'a>(
        &'a self,
        role_id: &'a str,
        permission: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let stmt = RBAC_SQL
                .for_dialect(self.backend.dialect())
                .auth_role_grant_permission;
            self.backend
                .execute_params(stmt, &[DbValue::from(role_id), DbValue::from(permission)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(())
        })
    }

    fn revoke_permission<'a>(
        &'a self,
        role_id: &'a str,
        permission: &'a str,
    ) -> BoxFuture<'a, Result<(), AuthError>> {
        Box::pin(async move {
            let stmt = RBAC_SQL
                .for_dialect(self.backend.dialect())
                .auth_role_revoke_permission;
            self.backend
                .execute_params(stmt, &[DbValue::from(role_id), DbValue::from(permission)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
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
            let tenant_sql = to_sql_tenant(tenant_id)?;
            let dialect = self.backend.dialect();
            let stmt = RBAC_SQL.for_dialect(dialect).auth_user_role_assign;
            let affected = self
                .backend
                .execute_params(
                    stmt,
                    &[
                        DbValue::from(user_id),
                        DbValue::from(tenant_sql),
                        DbValue::from(role_id),
                        DbValue::from(tenant_sql),
                    ],
                )
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            if affected == 0 {
                // Why: `INSERT ... SELECT ... WHERE r.tenant_id IN ('', tenant)` returns 0 rows
                // both for idempotent re-assignment and for missing/cross-tenant roles. Disambiguate
                // so cross-tenant assignments fail closed instead of silently succeeding.
                let lookup_stmt = RBAC_SQL.for_dialect(dialect).role_tenant_lookup;
                let rows = self
                    .backend
                    .fetch_all(lookup_stmt, &[DbValue::from(role_id)])
                    .await
                    .map_err(|e| AuthError::ProviderError(e.to_string()))?;
                let Some(row) = rows.into_iter().next() else {
                    return Err(AuthError::ProviderError(format!(
                        "role '{role_id}' not found"
                    )));
                };
                let role_tenant: String = row
                    .get("tenant_id")
                    .map_err(|e| AuthError::ProviderError(e.to_string()))?;
                if !role_tenant.is_empty() && role_tenant != tenant_sql {
                    return Err(AuthError::Forbidden);
                }
            }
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
            let tenant_sql = to_sql_tenant(tenant_id)?;
            let stmt = RBAC_SQL
                .for_dialect(self.backend.dialect())
                .auth_user_role_unassign;
            self.backend
                .execute_params(
                    stmt,
                    &[
                        DbValue::from(user_id),
                        DbValue::from(tenant_sql),
                        DbValue::from(role_id),
                    ],
                )
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(())
        })
    }

    fn effective_permissions<'a>(
        &'a self,
        user_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<BTreeSet<String>, AuthError>> {
        Box::pin(async move {
            let tenant_sql = to_sql_tenant(tenant_id)?;
            let stmt = RBAC_SQL
                .for_dialect(self.backend.dialect())
                .auth_user_effective_permissions;
            let rows = self
                .backend
                .fetch_all(stmt, &[DbValue::from(user_id), DbValue::from(tenant_sql)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            let mut perms = BTreeSet::new();
            for row in rows {
                let perm: String = row
                    .get("permission")
                    .map_err(|e| AuthError::ProviderError(e.to_string()))?;
                perms.insert(perm);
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
            let tenant_sql = to_sql_tenant(tenant_id)?;
            let stmt = RBAC_SQL
                .for_dialect(self.backend.dialect())
                .auth_user_roles_list;
            let rows = self
                .backend
                .fetch_all(stmt, &[DbValue::from(user_id), DbValue::from(tenant_sql)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            let mut seen = BTreeSet::new();
            let mut roles = Vec::new();
            for row in rows {
                let id: String = row
                    .get("id")
                    .map_err(|e| AuthError::ProviderError(e.to_string()))?;
                if seen.insert(id.clone()) {
                    roles.push(id);
                }
            }
            Ok(roles)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use rume_data::persistence::{Migrator, SqliteBackend};

    async fn setup_sqlite() -> Arc<SqliteBackend> {
        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        let migrator =
            Migrator::new().add_migrations(rume_data::persistence::migration::auth_migrations(
                rume_data::persistence::SqlDialect::Sqlite,
            ));
        migrator.run_pending(backend.as_ref()).await.unwrap();
        backend
    }

    #[tokio::test]
    async fn granting_a_permission_to_a_missing_role_is_an_error() {
        let backend = setup_sqlite().await;
        let store = SqlRoleStore::new(backend);

        let err = store
            .grant_permission("missing-role", "billing:write")
            .await
            .expect_err("a missing role must not silently accept a permission");
        let _ = err;
    }

    #[tokio::test]
    async fn sql_and_in_memory_role_stores_agree_across_the_full_lifecycle() {
        let backend = setup_sqlite().await;
        let sql = SqlRoleStore::new(backend);
        let memory = crate::auth::rbac::InMemoryRoleStore::new();

        assert_eq!(
            observe_role_lifecycle(&sql).await,
            observe_role_lifecycle(&memory).await,
            "SQL and in-memory RoleStore implementations must behave identically"
        );
    }

    /// Normalizes a store result into a deterministic, comparable string.
    fn observed<T: std::fmt::Debug>(result: &Result<T, AuthError>) -> String {
        match result {
            Ok(value) => format!("ok:{value:?}"),
            Err(_) => "err".to_owned(),
        }
    }

    async fn observe_role_lifecycle<S: RoleStore>(store: &S) -> Vec<String> {
        let mut log = Vec::new();
        let tenant = Some("tenant-1");

        let role = Role {
            id: "role-1".into(),
            tenant_id: tenant.map(str::to_owned),
            name: "admin".into(),
            description: "tenant admin".into(),
            permissions: vec!["a:read".into()],
        };
        log.push(format!(
            "create={}",
            observed(&store.create_role(&role).await)
        ));
        log.push(format!(
            "create_duplicate={}",
            observed(&store.create_role(&role).await)
        ));

        log.push(format!(
            "assign={}",
            observed(&store.assign_role("user-1", tenant, "role-1").await)
        ));
        log.push(format!(
            "effective_after_assign={:?}",
            store.effective_permissions("user-1", tenant).await
        ));
        log.push(format!(
            "user_roles={:?}",
            store.user_roles("user-1", tenant).await
        ));

        log.push(format!(
            "grant={}",
            observed(&store.grant_permission("role-1", "a:write").await)
        ));
        log.push(format!(
            "effective_after_grant={:?}",
            store.effective_permissions("user-1", tenant).await
        ));
        log.push(format!(
            "revoke={}",
            observed(&store.revoke_permission("role-1", "a:read").await)
        ));
        log.push(format!(
            "effective_after_revoke={:?}",
            store.effective_permissions("user-1", tenant).await
        ));

        log.push(format!(
            "unassign={}",
            observed(&store.unassign_role("user-1", tenant, "role-1").await)
        ));
        log.push(format!(
            "effective_after_unassign={:?}",
            store.effective_permissions("user-1", tenant).await
        ));

        log.push(format!(
            "delete={}",
            observed(&store.delete_role("role-1").await)
        ));
        log.push(format!(
            "delete_again={}",
            observed(&store.delete_role("role-1").await)
        ));
        log.push(format!(
            "grant_missing={}",
            observed(&store.grant_permission("role-1", "a:write").await)
        ));

        let global = Role {
            id: "role-global".into(),
            tenant_id: None,
            name: "auditor".into(),
            description: String::new(),
            permissions: vec!["audit:read".into()],
        };
        log.push(format!(
            "create_global={}",
            observed(&store.create_role(&global).await)
        ));
        log.push(format!(
            "assign_global={}",
            observed(&store.assign_role("user-1", None, "role-global").await)
        ));
        log.push(format!(
            "effective_tenant_sees_global={:?}",
            store.effective_permissions("user-1", tenant).await
        ));
        log.push(format!(
            "unassign_global={}",
            observed(&store.unassign_role("user-1", None, "role-global").await)
        ));
        log.push(format!(
            "effective_after_global_unassign={:?}",
            store.effective_permissions("user-1", tenant).await
        ));

        log
    }

    #[tokio::test]
    async fn sql_role_store_enforces_tenant_isolation_for_roles_and_permissions() {
        let backend = setup_sqlite().await;
        let store = SqlRoleStore::new(backend);

        store
            .create_role(&Role {
                id: "role-a-admin".into(),
                tenant_id: Some("tenant-a".into()),
                name: "admin".into(),
                description: "Tenant A admin".into(),
                permissions: vec!["billing:read".into(), "billing:write".into()],
            })
            .await
            .unwrap();

        store
            .create_role(&Role {
                id: "role-b-viewer".into(),
                tenant_id: Some("tenant-b".into()),
                name: "viewer".into(),
                description: "Tenant B viewer".into(),
                permissions: vec!["docs:read".into()],
            })
            .await
            .unwrap();

        store
            .assign_role("user-1", Some("tenant-a"), "role-a-admin")
            .await
            .unwrap();
        store
            .assign_role("user-1", Some("tenant-b"), "role-b-viewer")
            .await
            .unwrap();

        let perms_a = store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap();
        assert_eq!(
            perms_a,
            BTreeSet::from(["billing:read".to_string(), "billing:write".to_string()])
        );

        let perms_b = store
            .effective_permissions("user-1", Some("tenant-b"))
            .await
            .unwrap();
        assert_eq!(perms_b, BTreeSet::from(["docs:read".to_string()]));

        // Revoking a permission updates effective_permissions immediately.
        store
            .revoke_permission("role-a-admin", "billing:write")
            .await
            .unwrap();
        let perms_a_after = store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap();
        assert_eq!(perms_a_after, BTreeSet::from(["billing:read".to_string()]));
    }

    #[tokio::test]
    async fn sql_role_store_global_roles_deduplicate_and_query_cleanly_via_empty_sentinel() {
        let backend = setup_sqlite().await;
        let store = SqlRoleStore::new(backend);

        // Empty tenant_id string is rejected so it cannot collide with the global sentinel.
        let invalid_role = Role {
            id: "role-bad".into(),
            tenant_id: Some(String::new()),
            name: "bad".into(),
            description: String::new(),
            permissions: vec![],
        };
        assert!(store.create_role(&invalid_role).await.is_err());

        store
            .create_role(&Role {
                id: "role-global-auditor".into(),
                tenant_id: None,
                name: "auditor".into(),
                description: "Global auditor".into(),
                permissions: vec!["audit:read".into()],
            })
            .await
            .unwrap();

        // Assign globally and also in tenant-a to verify deduplication.
        store
            .assign_role("user-1", None, "role-global-auditor")
            .await
            .unwrap();
        store
            .assign_role("user-1", Some("tenant-a"), "role-global-auditor")
            .await
            .unwrap();

        let roles_in_a = store.user_roles("user-1", Some("tenant-a")).await.unwrap();
        assert_eq!(roles_in_a, vec!["role-global-auditor".to_string()]);

        let perms_in_a = store
            .effective_permissions("user-1", Some("tenant-a"))
            .await
            .unwrap();
        assert_eq!(perms_in_a, BTreeSet::from(["audit:read".to_string()]));

        let global_perms = store.effective_permissions("user-1", None).await.unwrap();
        assert_eq!(global_perms, BTreeSet::from(["audit:read".to_string()]));
    }

    #[tokio::test]
    async fn sql_role_store_rejects_cross_tenant_role_assignment_and_filters_permissions() {
        // 2. SqlRoleStore
        let backend = setup_sqlite().await;
        let sql_store = SqlRoleStore::new(Arc::clone(&backend));
        sql_store
            .create_role(&Role {
                id: "role-a".into(),
                tenant_id: Some("tenant-a".into()),
                name: "admin-a".into(),
                description: String::new(),
                permissions: vec!["a:secret".into()],
            })
            .await
            .unwrap();
        sql_store
            .create_role(&Role {
                id: "role-global".into(),
                tenant_id: None,
                name: "global".into(),
                description: String::new(),
                permissions: vec!["global:read".into()],
            })
            .await
            .unwrap();

        assert_eq!(
            sql_store
                .assign_role("user-1", Some("tenant-b"), "role-a")
                .await,
            Err(AuthError::Forbidden)
        );
        assert_eq!(
            sql_store.assign_role("user-1", None, "role-a").await,
            Err(AuthError::Forbidden)
        );
        // Idempotent valid re-assignment succeeds.
        sql_store
            .assign_role("user-1", Some("tenant-a"), "role-a")
            .await
            .unwrap();
        sql_store
            .assign_role("user-1", Some("tenant-a"), "role-a")
            .await
            .unwrap();
        sql_store
            .assign_role("user-1", Some("tenant-b"), "role-global")
            .await
            .unwrap();

        // Defense in depth: even if a rogue cross-tenant row existed in rume_user_roles,
        // effective_permissions must filter it out via rume_roles.tenant_id.
        backend
            .execute_params(
                "INSERT INTO rume_user_roles (user_id, tenant_id, role_id) VALUES (?, ?, ?)",
                &[
                    DbValue::from("user-1"),
                    DbValue::from("tenant-b"),
                    DbValue::from("role-a"),
                ],
            )
            .await
            .unwrap();
        assert_eq!(
            sql_store
                .effective_permissions("user-1", Some("tenant-b"))
                .await
                .unwrap(),
            BTreeSet::from(["global:read".to_string()])
        );
    }
}
