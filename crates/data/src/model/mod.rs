//! Optional typed model and query layer over Rume's SQL-first persistence.
//!
//! This module is enabled by the `model` feature. It adds compile-time checked
//! columns, composable conditions, and a small query builder on top of the
//! existing [`DatabaseBackend`] and [`FromRow`] machinery. Raw SQL and
//! `sql_assets!` remain first-class and can be mixed freely with models.
//!
//! The [`Model`] trait is normally derived with `#[derive(Model)]` from
//! `rume-macros`, which also generates typed column constants and `find`:
//!
//! ```
//! use rume_macros::Model;
//!
//! #[derive(Model)]
//! #[model(table = "posts", crate = "rume_data::model")]
//! struct Post {
//!     #[key]
//!     id: i64,
//!     title: String,
//!     #[default]
//!     views: i64,
//! }
//!
//! let _query = Post::query()
//!     .filter(Post::views.gt(100))
//!     .order_by(Post::id.desc())
//!     .limit(10);
//! ```

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;

use serde::de::DeserializeOwned;

mod column;
mod condition;
mod eager;
mod query;
mod relationship;
mod write;

pub use crate::persistence::{OffsetPage, OffsetPageRequest};
pub use column::{Aggregate, AggregateKind, Column, Order, OrderDirection};
pub use condition::Condition;
pub use eager::{EagerLoad, EagerQuery};
pub use query::ModelQuery;
pub use relationship::{BelongsTo, HasMany, HasOne};
pub use write::{ModelCreate, ModelUpdate};

// Re-exported so derive-generated code and downstream models can reference the
// runtime surface through one stable path (e.g. `rume::model::DbRow`).
pub use crate::persistence::builder::BuiltQuery;
pub use crate::persistence::{
    DatabaseBackend, DatabaseTransaction, DbRow, DbValue, FromDbValue, FromRow, PersistenceError,
    QueryExecutor, SqlDialect,
};
pub use rume_foundation::error::AppError;

/// Boxed future returned by [`Model::find_by_key`].
pub type ModelFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Explicit tenant scope for queries on a tenant-scoped model.
///
/// Constructing one validates the tenant ID. Pass it to
/// [`ModelQuery::for_tenant`] so the tenant predicate is added in exactly one
/// place:
///
/// ```
/// use rume_data::model::TenantScope;
/// use rume_macros::Model;
///
/// #[derive(Model)]
/// #[model(table = "posts", crate = "rume_data::model")]
/// struct Post {
///     #[key]
///     id: i64,
///     #[tenant]
///     tenant_id: String,
/// }
///
/// let scope = TenantScope::<Post>::new("acme").expect("valid tenant");
/// let _query = Post::query().for_tenant(&scope).expect("tenant scope");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantScope<M: Model> {
    tenant_id: String,
    marker: PhantomData<fn() -> M>,
}

impl<M: Model> TenantScope<M> {
    /// Creates a validated tenant scope.
    pub fn new(tenant_id: impl Into<String>) -> Result<Self, PersistenceError> {
        let tenant_id = tenant_id.into();
        validate_tenant_id(&tenant_id)?;
        Ok(Self {
            tenant_id,
            marker: PhantomData,
        })
    }

    /// The tenant ID carried by this scope.
    pub fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    /// Builds the tenant predicate for this scope.
    ///
    /// Fails closed when `M` declares no tenant column. This is the single
    /// choke point shared by queries, writes, and relationships.
    pub(crate) fn condition(&self) -> Result<Condition, PersistenceError> {
        tenant_condition::<M>(self.tenant_id())
    }
}

/// Validates a tenant ID: 1-128 ASCII letters, digits, `-`, `_`, or `.`.
///
/// This is the single choke point shared by [`TenantScope`] and the write
/// builders, so a tenant set directly on an insert cannot bypass the scope's
/// rules.
pub(crate) fn validate_tenant_id(tenant_id: &str) -> Result<(), PersistenceError> {
    let valid = !tenant_id.is_empty()
        && tenant_id.len() <= 128
        && tenant_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(PersistenceError::QueryFailed(
            "invalid tenant ID: expected 1-128 ASCII letters, digits, '-', '_', or '.'".to_string(),
        ))
    }
}

/// Builds the tenant predicate for `M`, failing closed when it has no tenant column.
pub(crate) fn tenant_condition<M: Model>(tenant_id: &str) -> Result<Condition, PersistenceError> {
    if let Some(condition) = M::tenant_condition(tenant_id) {
        return Ok(condition);
    }
    Err(PersistenceError::QueryFailed(match M::TENANT_COLUMN {
        Some(column) => format!(
            "model '{}' declares tenant column '{column}' but provides no tenant condition",
            M::TABLE
        ),
        None => format!("model '{}' has no tenant column", M::TABLE),
    }))
}

/// Maps a persistence failure to an opaque 500 while logging the real cause.
pub fn persistence_to_app_error(err: PersistenceError) -> AppError {
    tracing::error!(error = %err, "model persistence operation failed");
    AppError::internal("model persistence operation failed")
}

/// Fills a generated create builder from a request/input DTO.
///
/// Implemented by `#[derive(Fill)]`:
///
/// ```
/// use rume_data::model::FillFrom;
///
/// struct PostCreate { title: String }
/// struct NewPost { title: String }
///
/// impl FillFrom<NewPost> for PostCreate {
///     fn fill_from(self, input: NewPost) -> Self {
///         Self { title: input.title }
///     }
/// }
///
/// let create = PostCreate { title: String::new() }.fill_from(NewPost { title: "hi".into() });
/// assert_eq!(create.title, "hi");
/// ```
pub trait FillFrom<T> {
    /// Applies `input` to `self`, returning the updated value.
    fn fill_from(self, input: T) -> Self;
}

/// A struct-backed database row with a table, columns, and a primary key.
///
/// Implementations are usually generated by `#[derive(Model)]`, which also
/// generates a [`FromRow`] implementation and inherent `TABLE`, column, `query`,
/// `find`, `create`, and `update` items.
pub trait Model: FromRow + Sized + 'static {
    /// The table this model maps to.
    const TABLE: &'static str;

    /// The column names selected when hydrating this model.
    const COLUMNS: &'static [&'static str];

    /// The primary key column used by generated `find` methods.
    const PRIMARY_KEY: &'static str;

    /// Primary key type.
    type Key: Clone + Send + Into<DbValue> + FromDbValue + DeserializeOwned;

    /// Column holding the tenant ID, when the model is tenant-scoped.
    const TENANT_COLUMN: Option<&'static str> = None;

    /// Builds the tenant predicate for `tenant_id`, when tenant-scoped.
    fn tenant_condition(tenant_id: &str) -> Option<Condition> {
        let _ = tenant_id;
        None
    }

    /// Returns this row's value for `column`, or `None` when the column is not
    /// part of the model.
    ///
    /// Generated by `#[derive(Model)]` for every column. Eager loading uses it
    /// to group related rows by foreign key.
    fn column_value(&self, column: &str) -> Option<DbValue> {
        let _ = column;
        None
    }

    /// Finds a row by primary key.
    fn find_by_key<'a, B>(
        backend: &'a B,
        key: Self::Key,
    ) -> ModelFuture<'a, Result<Option<Self>, PersistenceError>>
    where
        B: DatabaseBackend + ?Sized;

    /// Starts a typed query for this model.
    fn query() -> ModelQuery<Self> {
        ModelQuery::new()
    }
}
