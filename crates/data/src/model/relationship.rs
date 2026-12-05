//! Explicit relationship handles for models.
//!
//! Relationships never load on field access. A handle carries the foreign key
//! value and exposes an explicit async `load`, so a query's I/O is always
//! visible in the call graph.

use std::marker::PhantomData;
use std::sync::{Arc, Mutex};

use crate::persistence::FromDbValue;
use crate::persistence::backend::{DatabaseBackend, DbValue};
use crate::persistence::error::PersistenceError;

use super::Model;

/// A loaded-on-demand `belongs to` relationship.
///
/// Hydrated by `#[derive(Model)]` from the foreign key column. `load` returns
/// `None` when the key is SQL `NULL`.
pub struct BelongsTo<T: Model> {
    key: DbValue,
    loaded: Arc<Mutex<Option<Arc<T>>>>,
    marker: PhantomData<fn() -> T>,
}

impl<T: Model> std::fmt::Debug for BelongsTo<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BelongsTo")
            .field("target", &std::any::type_name::<T>())
            .field("key", &self.key)
            .finish()
    }
}

impl<T: Model> Clone for BelongsTo<T> {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            loaded: Arc::clone(&self.loaded),
            marker: PhantomData,
        }
    }
}

impl<T: Model> PartialEq for BelongsTo<T> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl<T: Model> Eq for BelongsTo<T> {}

impl<T: Model> BelongsTo<T> {
    /// Creates a handle from a foreign key value.
    pub fn from_value(key: DbValue) -> Self {
        Self {
            key,
            loaded: Arc::new(Mutex::new(None)),
            marker: PhantomData,
        }
    }

    /// Replaces the eagerly-loaded row.
    pub fn set_loaded(&self, row: Option<T>) {
        self.set_loaded_shared(row.map(Arc::new));
    }

    /// Replaces the eagerly-loaded row with a shared value.
    pub fn set_loaded_shared(&self, row: Option<Arc<T>>) {
        *self
            .loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = row;
    }

    /// Reads the eagerly-loaded row without cloning.
    pub fn with_loaded<R>(&self, f: impl FnOnce(Option<&T>) -> R) -> R {
        let guard = self
            .loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        f(guard.as_deref())
    }

    /// Creates an unset handle (`NULL`).
    pub fn unset() -> Self {
        Self::from_value(DbValue::Null)
    }

    /// The stored foreign key value.
    pub fn key(&self) -> &DbValue {
        &self.key
    }

    /// Whether the foreign key is non-`NULL`.
    pub fn is_set(&self) -> bool {
        self.key != DbValue::Null
    }

    /// Loads the related model by primary key.
    ///
    /// Fails closed for tenant-scoped targets: use [`Self::load_for_tenant`] so
    /// the query carries the tenant predicate.
    ///
    /// Performs one query per call; use eager loading to batch.
    pub async fn load<B>(&self, backend: &B) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(None);
        }
        if T::TENANT_COLUMN.is_some() {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' requires tenant scope: call load_for_tenant(...)",
                T::TABLE
            )));
        }
        let key = T::Key::from_db_value(&self.key)?;
        T::find_by_key(backend, key).await
    }

    /// Loads the related model by primary key within `scope`.
    ///
    /// # Errors
    /// Returns an error when `T` declares no tenant column.
    pub async fn load_for_tenant<B>(
        &self,
        backend: &B,
        scope: &super::TenantScope<T>,
    ) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(None);
        }
        let key = T::Key::from_db_value(&self.key)?;
        let key_condition = super::condition::Condition::compare(
            T::TABLE,
            T::PRIMARY_KEY,
            super::condition::CompareOp::Eq,
            key.into(),
        );
        T::query()
            .for_tenant(scope)?
            .filter(key_condition)
            .first(backend)
            .await
    }
}

#[derive(Debug, Clone, PartialEq)]
struct FkHandle {
    foreign_key: &'static str,
    parent_key: DbValue,
}

/// A loaded-on-demand `has many` relationship.
pub struct HasMany<T: Model> {
    handle: FkHandle,
    loaded: Arc<Mutex<Vec<T>>>,
    marker: PhantomData<fn() -> T>,
}

impl<T: Model> std::fmt::Debug for HasMany<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HasMany")
            .field("target", &std::any::type_name::<T>())
            .field("foreign_key", &self.handle.foreign_key)
            .field("parent_key", &self.handle.parent_key)
            .finish()
    }
}

impl<T: Model> Clone for HasMany<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            loaded: Arc::clone(&self.loaded),
            marker: PhantomData,
        }
    }
}

impl<T: Model> PartialEq for HasMany<T> {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}

impl<T: Model> Eq for HasMany<T> {}

impl<T: Model> HasMany<T> {
    /// Creates a handle for `foreign_key = parent_key`.
    pub fn new(foreign_key: &'static str, parent_key: DbValue) -> Self {
        Self {
            handle: FkHandle {
                foreign_key,
                parent_key,
            },
            loaded: Arc::new(Mutex::new(Vec::new())),
            marker: PhantomData,
        }
    }

    /// Replaces eagerly-loaded children.
    pub fn set_loaded(&self, rows: Vec<T>) {
        *self
            .loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = rows;
    }

    /// Reads eagerly-loaded children without cloning.
    pub fn with_loaded<R>(&self, f: impl FnOnce(&[T]) -> R) -> R {
        let guard = self
            .loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        f(&guard)
    }

    /// An unset handle that loads nothing.
    pub fn empty() -> Self {
        Self::new("", DbValue::Null)
    }

    /// The child foreign key column.
    pub fn foreign_key(&self) -> &'static str {
        self.handle.foreign_key
    }

    /// The parent key value.
    pub fn parent_key(&self) -> &DbValue {
        &self.handle.parent_key
    }

    /// Whether this handle can query.
    pub fn is_set(&self) -> bool {
        self.handle.parent_key != DbValue::Null && !self.handle.foreign_key.is_empty()
    }

    /// Loads every child row.
    ///
    /// Fails closed for tenant-scoped targets: use [`Self::load_for_tenant`] so
    /// the query carries the tenant predicate.
    pub async fn load<B>(&self, backend: &B) -> Result<Vec<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        self.ensure_unscoped_target("load_for_tenant")?;
        self.load_unscoped(backend).await
    }

    async fn load_unscoped<B>(&self, backend: &B) -> Result<Vec<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(Vec::new());
        }
        let condition = super::condition::Condition::compare(
            T::TABLE,
            self.handle.foreign_key,
            super::condition::CompareOp::Eq,
            self.handle.parent_key.clone(),
        );
        T::query().filter(condition).get(backend).await
    }

    /// Loads every child row within `scope`.
    ///
    /// # Errors
    /// Returns an error when `T` declares no tenant column.
    pub async fn load_for_tenant<B>(
        &self,
        backend: &B,
        scope: &super::TenantScope<T>,
    ) -> Result<Vec<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(Vec::new());
        }
        let condition = super::condition::Condition::compare(
            T::TABLE,
            self.handle.foreign_key,
            super::condition::CompareOp::Eq,
            self.handle.parent_key.clone(),
        );
        T::query()
            .for_tenant(scope)?
            .filter(condition)
            .get(backend)
            .await
    }

    /// Loads the first child row.
    ///
    /// Fails closed for tenant-scoped targets: use [`Self::first_for_tenant`].
    pub async fn first<B>(&self, backend: &B) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        self.ensure_unscoped_target("first_for_tenant")?;
        self.first_unscoped(backend).await
    }

    async fn first_unscoped<B>(&self, backend: &B) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(None);
        }
        let condition = super::condition::Condition::compare(
            T::TABLE,
            self.handle.foreign_key,
            super::condition::CompareOp::Eq,
            self.handle.parent_key.clone(),
        );
        T::query().filter(condition).first(backend).await
    }

    /// Loads the first child row within `scope`.
    ///
    /// # Errors
    /// Returns an error when `T` declares no tenant column.
    pub async fn first_for_tenant<B>(
        &self,
        backend: &B,
        scope: &super::TenantScope<T>,
    ) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(None);
        }
        let condition = super::condition::Condition::compare(
            T::TABLE,
            self.handle.foreign_key,
            super::condition::CompareOp::Eq,
            self.handle.parent_key.clone(),
        );
        T::query()
            .for_tenant(scope)?
            .filter(condition)
            .first(backend)
            .await
    }

    fn ensure_unscoped_target(&self, tenant_method: &str) -> Result<(), PersistenceError> {
        if T::TENANT_COLUMN.is_some() {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' requires tenant scope: call {tenant_method}(...)",
                T::TABLE
            )));
        }
        Ok(())
    }
}

/// A loaded-on-demand `has one` relationship.
pub struct HasOne<T: Model> {
    handle: FkHandle,
    loaded: Arc<Mutex<Option<Arc<T>>>>,
    marker: PhantomData<fn() -> T>,
}

impl<T: Model> std::fmt::Debug for HasOne<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HasOne")
            .field("target", &std::any::type_name::<T>())
            .field("foreign_key", &self.handle.foreign_key)
            .field("parent_key", &self.handle.parent_key)
            .finish()
    }
}

impl<T: Model> Clone for HasOne<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            loaded: Arc::clone(&self.loaded),
            marker: PhantomData,
        }
    }
}

impl<T: Model> PartialEq for HasOne<T> {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}

impl<T: Model> Eq for HasOne<T> {}

impl<T: Model> HasOne<T> {
    /// Creates a handle for `foreign_key = parent_key`.
    pub fn new(foreign_key: &'static str, parent_key: DbValue) -> Self {
        Self {
            handle: FkHandle {
                foreign_key,
                parent_key,
            },
            loaded: Arc::new(Mutex::new(None)),
            marker: PhantomData,
        }
    }

    /// Replaces the eagerly-loaded child.
    pub fn set_loaded(&self, row: Option<T>) {
        self.set_loaded_shared(row.map(Arc::new));
    }

    /// Replaces the eagerly-loaded child with a shared value.
    pub fn set_loaded_shared(&self, row: Option<Arc<T>>) {
        *self
            .loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = row;
    }

    /// Reads the eagerly-loaded child without cloning.
    pub fn with_loaded<R>(&self, f: impl FnOnce(Option<&T>) -> R) -> R {
        let guard = self
            .loaded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        f(guard.as_deref())
    }

    /// An unset handle that loads nothing.
    pub fn empty() -> Self {
        Self::new("", DbValue::Null)
    }

    /// The child foreign key column.
    pub fn foreign_key(&self) -> &'static str {
        self.handle.foreign_key
    }

    /// The parent key value.
    pub fn parent_key(&self) -> &DbValue {
        &self.handle.parent_key
    }

    /// Whether this handle can query.
    pub fn is_set(&self) -> bool {
        self.handle.parent_key != DbValue::Null && !self.handle.foreign_key.is_empty()
    }

    /// Loads the child row.
    ///
    /// Fails closed for tenant-scoped targets: use [`Self::load_for_tenant`] so
    /// the query carries the tenant predicate.
    pub async fn load<B>(&self, backend: &B) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if T::TENANT_COLUMN.is_some() {
            return Err(PersistenceError::QueryFailed(format!(
                "model '{}' requires tenant scope: call load_for_tenant(...)",
                T::TABLE
            )));
        }
        if !self.is_set() {
            return Ok(None);
        }
        let condition = super::condition::Condition::compare(
            T::TABLE,
            self.handle.foreign_key,
            super::condition::CompareOp::Eq,
            self.handle.parent_key.clone(),
        );
        T::query().filter(condition).first(backend).await
    }

    /// Loads the child row within `scope`.
    ///
    /// # Errors
    /// Returns an error when `T` declares no tenant column.
    pub async fn load_for_tenant<B>(
        &self,
        backend: &B,
        scope: &super::TenantScope<T>,
    ) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(None);
        }
        let condition = super::condition::Condition::compare(
            T::TABLE,
            self.handle.foreign_key,
            super::condition::CompareOp::Eq,
            self.handle.parent_key.clone(),
        );
        T::query()
            .for_tenant(scope)?
            .filter(condition)
            .first(backend)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DbRow, ModelFuture};

    #[derive(Debug, PartialEq)]
    struct User {
        id: i64,
        name: String,
    }

    impl crate::persistence::FromRow for User {
        fn from_row(row: &DbRow) -> Result<Self, PersistenceError> {
            Ok(Self {
                id: row.get("id")?,
                name: row.get("name")?,
            })
        }
    }

    impl Model for User {
        const TABLE: &'static str = "users";
        const COLUMNS: &'static [&'static str] = &["id", "name"];
        const PRIMARY_KEY: &'static str = "id";
        type Key = i64;

        fn find_by_key<'a, B>(
            backend: &'a B,
            key: Self::Key,
        ) -> ModelFuture<'a, Result<Option<Self>, PersistenceError>>
        where
            B: DatabaseBackend + ?Sized,
        {
            Box::pin(async move {
                let _ = (backend, key);
                Ok(None)
            })
        }
    }

    #[test]
    fn unset_handles_report_and_skip_loading() {
        let handle = BelongsTo::<User>::unset();
        assert!(!handle.is_set());
        assert_eq!(handle.key(), &DbValue::Null);
    }

    #[test]
    fn set_handles_carry_the_key() {
        let handle = BelongsTo::<User>::from_value(DbValue::Int(7));
        assert!(handle.is_set());
        assert_eq!(handle.key(), &DbValue::Int(7));
    }

    #[test]
    fn has_handles_are_empty_until_set() {
        let many = HasMany::<User>::empty();
        assert!(!many.is_set());
        assert_eq!(many.foreign_key(), "");

        let one = HasOne::<User>::new("user_id", DbValue::Int(1));
        assert!(one.is_set());
        assert_eq!(one.foreign_key(), "user_id");
        assert_eq!(one.parent_key(), &DbValue::Int(1));
    }
}
