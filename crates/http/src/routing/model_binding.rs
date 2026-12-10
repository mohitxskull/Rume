//! Axum extractor that binds a route parameter to a database row.
//!
//! [`ModelPath<M, B>`] reads the single path parameter as `Model::Key`,
//! resolves an `Arc<B>` backend from the request state, loads the row, and
//! rejects with `404 Not Found` when it does not exist.
//!
//! ```ignore
//! #[derive(Clone)]
//! struct AppState { backend: Arc<SqliteBackend> }
//!
//! impl FromRef<AppState> for Arc<SqliteBackend> {
//!     fn from_ref(state: &AppState) -> Self { Arc::clone(&state.backend) }
//! }
//!
//! async fn show(post: ModelPath<Post, SqliteBackend>) -> Json<Post> {
//!     Json(post.into_inner())
//! }
//! ```
//!
//! The route must have exactly one path parameter (`/posts/{id}`); use a
//! handler-level `Path` extractor when a route needs several.

use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use axum::extract::{FromRef, FromRequestParts, Path};
use axum::http::request::Parts;
use rume_data::model::{DatabaseBackend, Model, persistence_to_app_error};
use rume_foundation::error::AppError;

/// Extracts a path key, loads the matching model from state, and 404s when the
/// row is missing.
pub struct ModelPath<M: Model, B>(M, PhantomData<fn() -> B>);

impl<M: Model, B> ModelPath<M, B> {
    /// Returns the loaded model.
    pub fn into_inner(self) -> M {
        self.0
    }
}

impl<M: Model, B> Deref for ModelPath<M, B> {
    type Target = M;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<M, B> std::fmt::Debug for ModelPath<M, B>
where
    M: Model + std::fmt::Debug,
    B: 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelPath")
            .field("model", &self.0)
            .field("backend", &std::any::type_name::<B>())
            .finish()
    }
}

impl<M, B, S> FromRequestParts<S> for ModelPath<M, B>
where
    M: Model + Send + Sync,
    B: DatabaseBackend + Send + Sync + 'static,
    S: Send + Sync,
    Arc<B>: FromRef<S>,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if M::TENANT_COLUMN.is_some() {
            // Why: querying a tenant-owned row by key alone would serve another
            // tenant's data; require the tenant-scoped extractor instead.
            tracing::error!(
                model = M::TABLE,
                "ModelPath used with a tenant-scoped model; use TenantModelPath"
            );
            return Err(AppError::internal(
                "model requires the tenant-scoped path extractor",
            ));
        }
        let Path(key) = Path::<M::Key>::from_request_parts(parts, state)
            .await
            .map_err(|_| AppError::bad_request("invalid path parameter"))?;

        let backend = <Arc<B> as FromRef<S>>::from_ref(state);
        let model = M::find_by_key(backend.as_ref(), key)
            .await
            .map_err(persistence_to_app_error)?
            .ok_or(AppError::NotFound)?;

        Ok(Self(model, PhantomData))
    }
}
