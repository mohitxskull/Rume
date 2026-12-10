//! PostgreSQL database fixture cloned from a migrated template.

use super::*;

/// A database created from a migrated template keyed by the migration set's checksum.
///
/// The first fixture for a given migration set creates and migrates the template;
/// later ones clone it with `CREATE DATABASE ... TEMPLATE`, which is much cheaper
/// than replaying migrations per test. Explicit [`Self::close`] surfaces cleanup
/// errors; `Drop` performs a best-effort synchronous drop.
#[cfg(feature = "postgres")]
pub struct PostgresTemplateFixture {
    database_name: String,
    pool: DatabasePool<rume_data::persistence::PostgresBackend>,
    admin_pool: Option<DatabasePool<rume_data::persistence::PostgresBackend>>,
    closed: bool,
}

#[cfg(feature = "postgres")]
static TEMPLATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(feature = "postgres")]
impl PostgresTemplateFixture {
    /// Creates an isolated database from the template for `migrator`.
    pub async fn create(
        admin_pool: &DatabasePool<rume_data::persistence::PostgresBackend>,
        migrator: &rume_data::persistence::Migrator,
    ) -> Result<Self, PersistenceError> {
        let checksum = migration_checksum(migrator);
        let template = format!("rume_template_{checksum:016x}");
        let database_name = format!("test_{}", rume_foundation::id::uuid_v4().simple());

        // Why: serialize template creation in-process so concurrent tests do not
        // race on `CREATE DATABASE` / migrations against the same template.
        let _guard = TEMPLATE_LOCK.lock().await;
        let exists = admin_pool
            .backend()
            .query_scalar_params(
                "SELECT 1 FROM pg_database WHERE datname = $1",
                &[rume_data::persistence::DbValue::from(template.as_str())],
            )
            .await?
            .is_some();
        if !exists {
            admin_pool
                .backend()
                .execute(&format!("CREATE DATABASE \"{template}\""))
                .await?;
            let mut config = admin_pool.config().clone();
            config.url = database_url(&config.url, &template)?;
            let backend = rume_data::persistence::PostgresBackend::connect(&config).await?;
            migrator.run_pending(&backend).await?;
            // Why: PostgreSQL refuses to clone a template with active sessions.
            backend.close().await;
        }

        admin_pool
            .backend()
            .execute(&format!(
                "CREATE DATABASE \"{database_name}\" TEMPLATE \"{template}\""
            ))
            .await?;

        let mut config = admin_pool.config().clone();
        config.url = database_url(&config.url, &database_name)?;
        let backend = rume_data::persistence::PostgresBackend::connect(&config).await?;
        let pool = DatabasePool::new(backend, config);

        Ok(Self {
            database_name,
            pool,
            admin_pool: Some(admin_pool.clone()),
            closed: false,
        })
    }

    /// Returns the created database name.
    pub fn database_name(&self) -> &str {
        &self.database_name
    }

    /// Returns the pool scoped to this test's database.
    pub fn pool(&self) -> &DatabasePool<rume_data::persistence::PostgresBackend> {
        &self.pool
    }

    /// Drains the scoped pool and drops the database.
    pub async fn close(mut self) -> Result<(), PersistenceError> {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.pool.close_async())
            .await
            .map_err(|e| {
                PersistenceError::ConnectionFailed(format!(
                    "timed out draining pool for database '{}': {e}",
                    self.database_name
                ))
            })?;
        if let Some(admin) = self.admin_pool.as_ref() {
            admin
                .backend()
                .execute_params(
                    TERMINATE_SQL,
                    &[rume_data::persistence::DbValue::from(
                        self.database_name.as_str(),
                    )],
                )
                .await?;
            admin
                .backend()
                .execute(&format!(
                    "DROP DATABASE IF EXISTS \"{}\"",
                    self.database_name
                ))
                .await?;
        }
        self.closed = true;
        self.admin_pool = None;
        Ok(())
    }
}

#[cfg(feature = "postgres")]
impl std::ops::Deref for PostgresTemplateFixture {
    type Target = DatabasePool<rume_data::persistence::PostgresBackend>;

    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

#[cfg(feature = "postgres")]
impl std::fmt::Debug for PostgresTemplateFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresTemplateFixture")
            .field("database_name", &self.database_name)
            .field("closed", &self.closed)
            .finish()
    }
}

#[cfg(feature = "postgres")]
impl Drop for PostgresTemplateFixture {
    fn drop(&mut self) {
        if !self.closed
            && let Some(admin) = self.admin_pool.take()
        {
            drop_database_sync(admin, &self.database_name);
        }
    }
}

#[cfg(feature = "postgres")]
const TERMINATE_SQL: &str = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
     WHERE datname = $1 AND pid <> pg_backend_pid()";

#[cfg(feature = "postgres")]
fn drop_database_sync(
    admin: DatabasePool<rume_data::persistence::PostgresBackend>,
    database: &str,
) {
    let drop_sql = format!("DROP DATABASE IF EXISTS \"{database}\"");
    let terminate_param = database.to_string();
    let timeout = std::time::Duration::from_secs(5);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                let _ = handle.block_on(tokio::time::timeout(timeout, async {
                    let params = [rume_data::persistence::DbValue::from(
                        terminate_param.as_str(),
                    )];
                    let _ = admin
                        .backend()
                        .query_scalar_params(TERMINATE_SQL, &params)
                        .await;
                    let _ = admin.backend().execute(&drop_sql).await;
                }));
            });
        }
        _ => {
            let mut config = admin.config().clone();
            config.max_connections = 1;
            config.min_connections = 0;
            drop(admin);
            let _ = std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(async move {
                        let _ = tokio::time::timeout(timeout, async {
                            if let Ok(backend) =
                                rume_data::persistence::PostgresBackend::connect(&config).await
                            {
                                let params = [rume_data::persistence::DbValue::from(
                                    terminate_param.as_str(),
                                )];
                                let _ = backend.query_scalar_params(TERMINATE_SQL, &params).await;
                                let _ = backend.execute(&drop_sql).await;
                                backend.close().await;
                            }
                        })
                        .await;
                    });
                }
            })
            .join();
        }
    }
}

/// Stable-in-process checksum of a migration set.
fn migration_checksum(migrator: &rume_data::persistence::Migrator) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for migration in migrator.migrations() {
        migration.id.hash(&mut hasher);
        migration.up_sql.hash(&mut hasher);
        migration.down_sql.hash(&mut hasher);
        migration.non_transactional.hash(&mut hasher);
    }
    hasher.finish()
}

/// Replaces the database path segment of a PostgreSQL URL, preserving query and fragment.
fn database_url(base_url: &str, database: &str) -> Result<String, PersistenceError> {
    let mut url = url::Url::parse(base_url)
        .map_err(|e| PersistenceError::ConnectionFailed(format!("invalid database URL: {e}")))?;
    url.set_path(&format!("/{database}"));
    Ok(url.to_string())
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use super::*;

    #[test]
    fn database_url_replaces_path_and_keeps_query_and_fragment() {
        let url = database_url(
            "postgres://user:pass@localhost:5432/old?sslmode=require#frag",
            "test_abc",
        )
        .expect("url");
        let parsed = url::Url::parse(&url).expect("parse");
        assert_eq!(parsed.path(), "/test_abc");
        assert_eq!(parsed.query(), Some("sslmode=require"));
        assert_eq!(parsed.fragment(), Some("frag"));
    }

    #[test]
    fn migration_checksum_tracks_the_migration_set() {
        use rume_data::persistence::{Migration, Migrator};

        let one = Migrator::new().add_migration(Migration::from_sql(
            "1",
            "a",
            "CREATE TABLE a (id INT);",
        ));
        let same = Migrator::new().add_migration(Migration::from_sql(
            "1",
            "a",
            "CREATE TABLE a (id INT);",
        ));
        let different = Migrator::new().add_migration(Migration::from_sql(
            "1",
            "a",
            "CREATE TABLE b (id INT);",
        ));
        assert_eq!(migration_checksum(&one), migration_checksum(&same));
        assert_ne!(migration_checksum(&one), migration_checksum(&different));
    }
}
