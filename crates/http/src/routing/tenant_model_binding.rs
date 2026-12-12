//! Tenant-scoped [`ModelPath`]: binds a path parameter to a tenant-owned row.
//!
//! [`ModelPath`] queries by primary key only. For a `#[tenant]` model that is a
//! cross-tenant read waiting to happen (the row exists, so it would be served).
//! [`TenantModelPath`] additionally requires the request's tenant and filters
//! the query by it, so another tenant's row 404s like a missing one.

use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use axum::extract::{FromRef, FromRequestParts, Path};
use axum::http::request::Parts;
use rume_data::model::{Column, DatabaseBackend, Model, TenantScope, persistence_to_app_error};
use rume_foundation::error::AppError;

/// Extracts a path key, loads the matching model **within the request tenant**,
/// and 404s when the row is missing or belongs to another tenant.
///
/// Only compiles for tenant-scoped models (`M::TENANT_COLUMN` must be `Some`).
pub struct TenantModelPath<M: Model, B>(M, PhantomData<fn() -> B>);

impl<M: Model, B> TenantModelPath<M, B> {
    /// Returns the loaded model.
    pub fn into_inner(self) -> M {
        self.0
    }
}

impl<M: Model, B> Deref for TenantModelPath<M, B> {
    type Target = M;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<M, B> std::fmt::Debug for TenantModelPath<M, B>
where
    M: Model + std::fmt::Debug,
    B: 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantModelPath")
            .field("model", &self.0)
            .field("backend", &std::any::type_name::<B>())
            .finish()
    }
}

impl<M, B, S> FromRequestParts<S> for TenantModelPath<M, B>
where
    M: Model + Send + Sync,
    B: DatabaseBackend + Send + Sync + 'static,
    S: Send + Sync,
    Arc<B>: FromRef<S>,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Some(tenant_column) = M::TENANT_COLUMN else {
            // Why: a non-tenant model has no tenant predicate to apply; using
            // this extractor anyway would silently serve cross-tenant rows.
            tracing::error!(
                model = M::TABLE,
                "TenantModelPath used with a non-tenant model"
            );
            return Err(AppError::internal(
                "tenant path extractor requires a tenant-scoped model",
            ));
        };
        let _ = tenant_column;

        let Path(key) = Path::<M::Key>::from_request_parts(parts, state)
            .await
            .map_err(|_| AppError::bad_request("invalid path parameter"))?;
        let tenant = parts
            .extensions
            .get::<rume_foundation::identity::RequestIdentity>()
            .and_then(|identity| identity.tenant())
            .map(|tenant| tenant.as_str().to_string())
            .ok_or_else(|| AppError::bad_request("tenant identity required"))?;

        let scope = TenantScope::<M>::new(tenant).map_err(persistence_to_app_error)?;
        let query = M::query()
            .filter(Column::<M::Key>::new(M::TABLE, M::PRIMARY_KEY).eq(key))
            .for_tenant(&scope)
            .map_err(persistence_to_app_error)?;

        let backend = <Arc<B> as FromRef<S>>::from_ref(state);
        let model = query
            .first(backend.as_ref())
            .await
            .map_err(persistence_to_app_error)?
            .ok_or(AppError::NotFound)?;

        Ok(Self(model, PhantomData))
    }
}
