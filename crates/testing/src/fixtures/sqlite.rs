use super::TestTransactionFixture;
use super::*;

/// An isolated SQLite database backed by a temporary file on disk.
///
/// The file is removed deterministically by [`SqliteTestFixture::close`]. `Drop`
/// makes a best-effort removal, which cannot succeed on Windows while a
/// connection is still open.
#[cfg(feature = "sqlite")]
pub struct SqliteTestFixture {
    path: PathBuf,
    pool: Option<DatabasePool<rume_data::persistence::SqliteBackend>>,
    closed: bool,
}

#[cfg(feature = "sqlite")]
impl SqliteTestFixture {
    /// Creates a unique temporary SQLite database file and initializes a connection pool.
    pub async fn create() -> Result<Self, PersistenceError> {
        let temp_dir = std::env::temp_dir();
        let db_name = format!("rume_test_{}.db", uuid::Uuid::new_v4().simple());
        let path = temp_dir.join(db_name);
        let path_str = path.to_string_lossy().to_string();

        let backend = rume_data::persistence::SqliteBackend::open(&path_str).await?;
        let config = DatabaseConfig::new(format!("sqlite://{path_str}"));
        let pool = DatabasePool::new(backend, config);

        Ok(Self {
            path,
            pool: Some(pool),
            closed: false,
        })
    }

    /// Returns a reference to the database pool.
    pub fn pool(&self) -> &DatabasePool<rume_data::persistence::SqliteBackend> {
        self.pool.as_ref().expect("sqlite test pool active")
    }

    /// Returns the file path of the temporary SQLite database.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Begins an isolated transaction wrapped in a [`TestTransactionFixture`].
    pub async fn begin_test_tx(
        &self,
    ) -> Result<TestTransactionFixture<rume_data::persistence::SqliteTransaction>, PersistenceError>
    {
        let tx = self.pool().backend().begin_transaction().await?;
        Ok(TestTransactionFixture::new(tx))
    }

    /// Explicitly drains the pool and deletes temporary files, returning any errors to the test runner.
    pub async fn close(mut self) -> Result<(), PersistenceError> {
        // 1. Drain and close connection pool before unlinking files.
        // Why: SQLx `Pool::close()` waits indefinitely if a transaction returned by
        // `begin_test_tx()` is still alive. Bound the drain so `close()` returns a timeout
        // error instead of hanging, leaving `self.closed == false` so `Drop` still unlinks
        // the temporary database and sidecar files.
        if let Some(pool) = self.pool.as_ref() {
            tokio::time::timeout(std::time::Duration::from_secs(5), pool.close_async())
                .await
                .map_err(|e| {
                    PersistenceError::ConnectionFailed(format!(
                        "timed out draining sqlite pool for '{}' (is a transaction still open?): {e}",
                        self.path.display()
                    ))
                })?;
        }
        // 2. Remove database and WAL/SHM sidecar files deterministically, propagating
        //    any error other than `NotFound`.
        async fn remove_if_present(file: &Path) -> Result<(), PersistenceError> {
            match tokio::fs::remove_file(file).await {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(PersistenceError::ConnectionFailed(format!(
                    "failed to remove {}: {e}",
                    file.display()
                ))),
            }
        }
        let path = self.path.clone();
        let wal = PathBuf::from(format!("{}-wal", path.display()));
        let shm = PathBuf::from(format!("{}-shm", path.display()));
        remove_if_present(&wal).await?;
        remove_if_present(&shm).await?;
        remove_if_present(&path).await?;
        // Why: mark closed only after pool shutdown and file removal succeed so
        // cancelling `close()` mid-await still lets `Drop` clean up the temp files.
        self.closed = true;
        self.pool = None;
        Ok(())
    }
}

#[cfg(feature = "sqlite")]
impl std::ops::Deref for SqliteTestFixture {
    type Target = DatabasePool<rume_data::persistence::SqliteBackend>;
    fn deref(&self) -> &Self::Target {
        self.pool()
    }
}

#[cfg(feature = "sqlite")]
impl std::fmt::Debug for SqliteTestFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTestFixture")
            .field("path", &self.path)
            .field("closed", &self.closed)
            .finish()
    }
}

#[cfg(feature = "sqlite")]
impl Drop for SqliteTestFixture {
    fn drop(&mut self) {
        // Why: drop the pool before unlinking so SQLite file handles are released first.
        drop(self.pool.take());
        if !self.closed {
            let path = self.path.clone();
            let _ = std::fs::remove_file(format!("{}-wal", path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", path.display()));
            let _ = std::fs::remove_file(&path);
        }
    }
}
