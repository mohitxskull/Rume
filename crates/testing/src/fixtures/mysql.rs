//! Isolated MySQL database fixture.

use super::*;

/// An isolated MySQL database (`test_<uuid>`) created per test and dropped on teardown.
///
/// Explicit teardown via [`Self::close`] surfaces cleanup errors; `Drop` performs a
/// best-effort synchronous `DROP DATABASE`.
#[cfg(feature = "mysql")]
pub struct MysqlDatabaseFixture {
    database_name: String,
    pool: DatabasePool<rume_data::persistence::MysqlBackend>,
    admin_pool: Option<DatabasePool<rume_data::persistence::MysqlBackend>>,
    closed: bool,
}

#[cfg(feature = "mysql")]
impl MysqlDatabaseFixture {
    /// Creates a fresh database on the server behind `admin_pool`.
    pub async fn create(
        admin_pool: &DatabasePool<rume_data::persistence::MysqlBackend>,
    ) -> Result<Self, PersistenceError> {
        let database_name = format!("test_{}", rume_foundation::id::uuid_v4().simple());
        admin_pool
            .backend()
            .execute(&format!("CREATE DATABASE `{database_name}`"))
            .await?;

        let mut config = admin_pool.config().clone();
        config.url = scoped_database_url(&config.url, &database_name)?;
        let backend = rume_data::persistence::MysqlBackend::connect(&config).await?;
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
    pub fn pool(&self) -> &DatabasePool<rume_data::persistence::MysqlBackend> {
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
                .execute(&format!("DROP DATABASE IF EXISTS `{}`", self.database_name))
                .await?;
        }
        self.closed = true;
        self.admin_pool = None;
        Ok(())
    }
}

#[cfg(feature = "mysql")]
impl std::ops::Deref for MysqlDatabaseFixture {
    type Target = DatabasePool<rume_data::persistence::MysqlBackend>;

    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

#[cfg(feature = "mysql")]
impl std::fmt::Debug for MysqlDatabaseFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlDatabaseFixture")
            .field("database_name", &self.database_name)
            .field("closed", &self.closed)
            .finish()
    }
}

#[cfg(feature = "mysql")]
impl Drop for MysqlDatabaseFixture {
    fn drop(&mut self) {
        if !self.closed
            && let Some(admin) = self.admin_pool.take()
        {
            drop_database_sync(admin, &self.database_name);
        }
    }
}

#[cfg(feature = "mysql")]
fn drop_database_sync(admin: DatabasePool<rume_data::persistence::MysqlBackend>, database: &str) {
    let drop_sql = format!("DROP DATABASE IF EXISTS `{database}`");
    let timeout = std::time::Duration::from_secs(5);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                let _ = handle.block_on(tokio::time::timeout(
                    timeout,
                    admin.backend().execute(&drop_sql),
                ));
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
                                rume_data::persistence::MysqlBackend::connect(&config).await
                            {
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

/// Replaces the database path segment of a MySQL URL, preserving query and fragment.
#[cfg(feature = "mysql")]
fn scoped_database_url(base_url: &str, database: &str) -> Result<String, PersistenceError> {
    let mut url = url::Url::parse(base_url)
        .map_err(|e| PersistenceError::ConnectionFailed(format!("invalid database URL: {e}")))?;
    url.set_path(&format!("/{database}"));
    Ok(url.to_string())
}

#[cfg(all(test, feature = "mysql"))]
mod tests {
    use super::*;

    #[test]
    fn scoped_url_replaces_database_and_keeps_query_and_fragment() {
        let url = scoped_database_url(
            "mysql://user:pass@localhost:3306/old?ssl-mode=required#frag",
            "test_abc",
        )
        .expect("url");
        let parsed = url::Url::parse(&url).expect("parse");
        assert_eq!(parsed.path(), "/test_abc");
        assert_eq!(parsed.query(), Some("ssl-mode=required"));
        assert_eq!(parsed.fragment(), Some("frag"));
    }
}
