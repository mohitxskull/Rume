//! Explicit relationship handles for models.
//!
//! Relationships never load on field access. A handle carries the foreign key
//! value and exposes an explicit async `load`, so a query's I/O is always
//! visible in the call graph.

use std::marker::PhantomData;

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
            marker: PhantomData,
        }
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
    /// Performs one query per call; use eager loading to batch.
    pub async fn load<B>(&self, backend: &B) -> Result<Option<T>, PersistenceError>
    where
        B: DatabaseBackend + ?Sized,
    {
        if !self.is_set() {
            return Ok(None);
        }
        let key = T::Key::from_db_value(&self.key)?;
        T::find_by_key(backend, key).await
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
}
