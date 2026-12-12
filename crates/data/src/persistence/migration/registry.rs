//! A migration registry that rejects duplicate IDs at registration time.

use std::collections::BTreeSet;
use std::fmt;

use super::runner::Migrator;
use crate::persistence::migration::Migration;

/// Two migrations were registered with the same ID.
///
/// Duplicate IDs used to panic during startup; surfacing them as a typed error
/// lets a module composition step report which module collided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMigrationId {
    /// The duplicated migration ID.
    pub id: String,
}

impl fmt::Display for DuplicateMigrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "duplicate migration id: {}", self.id)
    }
}

impl std::error::Error for DuplicateMigrationId {}

/// Collects migrations from several crates and builds one [`Migrator`].
#[derive(Debug, Default, Clone)]
pub struct MigrationRegistry {
    migrations: Vec<Migration>,
    ids: BTreeSet<String>,
}

impl MigrationRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one migration, rejecting a duplicate ID.
    pub fn add(&mut self, migration: Migration) -> Result<(), DuplicateMigrationId> {
        if !self.ids.insert(migration.id.clone()) {
            return Err(DuplicateMigrationId {
                id: migration.id.clone(),
            });
        }
        self.migrations.push(migration);
        Ok(())
    }

    /// Registers many migrations, stopping at the first duplicate.
    pub fn extend(
        &mut self,
        migrations: impl IntoIterator<Item = Migration>,
    ) -> Result<(), DuplicateMigrationId> {
        for migration in migrations {
            self.add(migration)?;
        }
        Ok(())
    }

    /// Registered migration IDs in registration order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.migrations
            .iter()
            .map(|migration| migration.id.as_str())
    }

    /// Number of registered migrations.
    pub fn len(&self) -> usize {
        self.migrations.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.migrations.is_empty()
    }

    /// Consumes the registry into a [`Migrator`] preserving registration order.
    pub fn into_migrator(self) -> Migrator {
        Migrator::new().add_migrations(self.migrations)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn rejects_duplicate_ids_without_adding_the_second() {
        let mut registry = MigrationRegistry::new();
        registry
            .add(Migration::from_sql("a", "first", "SELECT 1;"))
            .expect("first");
        let err = registry
            .add(Migration::from_sql("a", "second", "SELECT 2;"))
            .expect_err("duplicate");
        assert_eq!(err.id, "a");
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.into_migrator().migrations().len(), 1);
    }

    #[test]
    fn keeps_registration_order() {
        let mut registry = MigrationRegistry::new();
        registry
            .extend([
                Migration::from_sql("b", "b", "SELECT 1;"),
                Migration::from_sql("a", "a", "SELECT 2;"),
            ])
            .expect("distinct");
        let ids: Vec<String> = registry
            .into_migrator()
            .migrations()
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert_eq!(ids, vec!["b", "a"]);
    }

    proptest! {
        #[test]
        fn preserves_registration_order(ids in proptest::collection::vec("[a-z]{1,8}", 0..20)) {
            let mut seen = BTreeSet::new();
            let ids: Vec<String> = ids.into_iter().filter(|id| seen.insert(id.clone())).collect();

            let mut registry = MigrationRegistry::new();
            for id in &ids {
                registry
                    .add(Migration::from_sql(id.clone(), "test", "SELECT 1;"))
                    .expect("distinct ids");
            }
            let got: Vec<String> = registry
                .into_migrator()
                .migrations()
                .iter()
                .map(|migration| migration.id.clone())
                .collect();
            prop_assert_eq!(got, ids);
        }
    }
}
