//! Tower layer enforcing dynamic ABAC permissions.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use axum::response::IntoResponse;
use rume_foundation::error::AppError;

use crate::auth::error::AuthError;
use crate::auth::identity::AuthUser;
use crate::auth::session::BoxFuture;
use crate::tenant::model::Tenant;

use super::{AbacContext, AbacPolicy, RoleStore};

/// Dynamic permission check backed by a live [`RoleStore`].
#[derive(Debug, Clone)]
pub struct RequireDynamicPermission<S: RoleStore> {
    store: Arc<S>,
    permission: String,
}

impl<S: RoleStore> RequireDynamicPermission<S> {
    /// Creates a policy requiring `permission` in `store`.
    pub fn new(store: Arc<S>, permission: impl Into<String>) -> Self {
        Self {
            store,
            permission: permission.into(),
        }
    }
}

impl<S: RoleStore> AbacPolicy for RequireDynamicPermission<S> {
    fn evaluate<'a>(&'a self, ctx: &'a AbacContext) -> BoxFuture<'a, Result<bool, AuthError>> {
        Box::pin(async move {
            let resolved_tenant = ctx.tenant_id.as_deref().or(ctx.user.tenant_id.as_deref());
            let perms = self
                .store
                .effective_permissions(&ctx.user.id, resolved_tenant)
                .await?;
            Ok(perms.contains(&self.permission))
        })
    }
}

/// Tower layer enforcing an [`AbacPolicy`] on incoming requests.
#[derive(Clone)]
pub struct DynamicPolicyLayer<P: AbacPolicy> {
    policy: Arc<P>,
    action: String,
    resource_type: String,
}

impl<P: AbacPolicy> std::fmt::Debug for DynamicPolicyLayer<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicPolicyLayer")
            .field("action", &self.action)
            .field("resource_type", &self.resource_type)
            .finish()
    }
}

impl<P: AbacPolicy> DynamicPolicyLayer<P> {
    /// Creates a new [`DynamicPolicyLayer`].
    pub fn new(
        policy: Arc<P>,
        action: impl Into<String>,
        resource_type: impl Into<String>,
    ) -> Self {
        Self {
            policy,
            action: action.into(),
            resource_type: resource_type.into(),
        }
    }
}

impl<S, P: AbacPolicy> tower::Layer<S> for DynamicPolicyLayer<P> {
    type Service = DynamicPolicyService<S, P>;

    fn layer(&self, inner: S) -> Self::Service {
        DynamicPolicyService {
            inner,
            policy: Arc::clone(&self.policy),
            action: self.action.clone(),
            resource_type: self.resource_type.clone(),
        }
    }
}

/// Tower service for [`DynamicPolicyLayer`].
pub struct DynamicPolicyService<S, P: AbacPolicy> {
    inner: S,
    policy: Arc<P>,
    action: String,
    resource_type: String,
}

impl<S: Clone, P: AbacPolicy> Clone for DynamicPolicyService<S, P> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            policy: Arc::clone(&self.policy),
            action: self.action.clone(),
            resource_type: self.resource_type.clone(),
        }
    }
}

impl<S, P> tower::Service<axum::http::Request<axum::body::Body>> for DynamicPolicyService<S, P>
where
    S: tower::Service<
            axum::http::Request<axum::body::Body>,
            Response = axum::http::Response<axum::body::Body>,
        > + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
    P: AbacPolicy,
{
    type Response = axum::http::Response<axum::body::Body>;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let policy = Arc::clone(&self.policy);
        let action = self.action.clone();
        let resource_type = self.resource_type.clone();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let Some(user) = req.extensions().get::<AuthUser>().cloned() else {
                return Ok(AppError::Unauthorized.into_response());
            };

            let request_tenant = req.extensions().get::<Tenant>().map(|t| t.id.as_str());
            // Why: fail closed whenever both the resolved request `Tenant` and the
            // authenticated user's `tenant_id` are present and disagree, providing
            // defense-in-depth independent of `TenantMembershipLayer` ordering (`RC-17`).
            if let (Some(req_tid), Some(user_tid)) = (request_tenant, user.tenant_id.as_deref())
                && req_tid != user_tid
            {
                return Ok(AppError::Forbidden.into_response());
            }

            let tenant_id = request_tenant
                .map(str::to_owned)
                .or_else(|| user.tenant_id.clone());

            let ctx = AbacContext {
                user,
                tenant_id,
                action,
                resource_type,
                resource_id: None,
                attributes: BTreeMap::new(),
            };

            match policy.evaluate(&ctx).await {
                Ok(true) => inner.call(req).await,
                Ok(false) => Ok(AppError::Forbidden.into_response()),
                Err(err) => Ok(AppError::from(err).into_response()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, Response, StatusCode};
    use tower::{Layer, ServiceExt};

    use super::*;
    use crate::auth::rbac::{InMemoryRoleStore, Role, SqlRoleStore};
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
    async fn require_dynamic_permission_and_dynamic_policy_layer_enforce_live_revocation() {
        let backend = setup_sqlite().await;
        let store = Arc::new(SqlRoleStore::new(backend));

        store
            .create_role(&Role {
                id: "role-editor".into(),
                tenant_id: Some("tenant-1".into()),
                name: "editor".into(),
                description: String::new(),
                permissions: vec!["invoice:write".into()],
            })
            .await
            .unwrap();
        store
            .assign_role("user-1", Some("tenant-1"), "role-editor")
            .await
            .unwrap();

        let policy = Arc::new(RequireDynamicPermission::new(
            Arc::clone(&store),
            "invoice:write",
        ));
        let layer = DynamicPolicyLayer::new(policy, "write", "invoice");
        let svc = layer.layer(tower::service_fn(|_req: Request<Body>| async {
            Ok::<_, std::convert::Infallible>(Response::new(Body::from("ok")))
        }));

        // Unauthenticated -> 401.
        let unauth_resp = svc
            .clone()
            .oneshot(Request::builder().body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

        // Authenticated + Tenant -> 200.
        let mut req_ok = Request::builder().body(Body::empty()).unwrap();
        req_ok.extensions_mut().insert(AuthUser::new("user-1"));
        req_ok
            .extensions_mut()
            .insert(Tenant::new("tenant-1", "t1"));
        let ok_resp = svc.clone().oneshot(req_ok).await.unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);

        // Revoke permission live -> 403.
        store
            .revoke_permission("role-editor", "invoice:write")
            .await
            .unwrap();
        let mut req_denied = Request::builder().body(Body::empty()).unwrap();
        req_denied.extensions_mut().insert(AuthUser::new("user-1"));
        req_denied
            .extensions_mut()
            .insert(Tenant::new("tenant-1", "t1"));
        let denied_resp = svc.oneshot(req_denied).await.unwrap();
        assert_eq!(denied_resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn dynamic_policy_service_fails_closed_on_tenant_mismatch() {
        let store = Arc::new(InMemoryRoleStore::new());
        store
            .create_role(&Role {
                id: "role-global".into(),
                tenant_id: None,
                name: "global-editor".into(),
                description: String::new(),
                permissions: vec!["invoice:write".into()],
            })
            .await
            .unwrap();
        store
            .assign_role("user-1", None, "role-global")
            .await
            .unwrap();

        let policy = Arc::new(RequireDynamicPermission::new(store, "invoice:write"));
        let layer = DynamicPolicyLayer::new(policy, "write", "invoice");
        let make_svc = || {
            layer.layer(tower::service_fn(|_req: Request<Body>| async {
                Ok::<_, std::convert::Infallible>(Response::new(Body::from("ok")))
            }))
        };

        // User belongs to tenant-a, request targets tenant-b -> 403 Forbidden even with global role.
        let mut mismatched = Request::builder().body(Body::empty()).unwrap();
        mismatched
            .extensions_mut()
            .insert(AuthUser::new("user-1").with_tenant_id("tenant-a"));
        mismatched
            .extensions_mut()
            .insert(Tenant::new("tenant-b", "tb"));
        let resp = make_svc().oneshot(mismatched).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Matching tenant -> 200 OK.
        let mut matched = Request::builder().body(Body::empty()).unwrap();
        matched
            .extensions_mut()
            .insert(AuthUser::new("user-1").with_tenant_id("tenant-a"));
        matched
            .extensions_mut()
            .insert(Tenant::new("tenant-a", "ta"));
        let resp_ok = make_svc().oneshot(matched).await.unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);
    }
}
