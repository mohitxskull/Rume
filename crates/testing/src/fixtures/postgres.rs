use super::*;

/// An isolated PostgreSQL schema (`test_<uuid>`) created per test and dropped with `CASCADE` on teardown.
///
/// # Teardown & Runtime Semantics
/// - Explicit teardown via [`Self::close`] is always preferred as it surfaces cleanup errors.
/// - On `multi_thread` Tokio runtimes: `Drop` uses `tokio::task::block_in_place` to synchronously
///   execute `DROP SCHEMA ... CASCADE` (5s timeout).
/// - On `current_thread` runtimes or outside Tokio: `Drop` opens a fresh 1-connection pool on a
///   joined helper OS thread, terminates any lingering server backends scoped to this schema
///   (releasing table/schema locks immediately), and synchronously runs `DROP SCHEMA ... CASCADE`
///   (5s timeout) before `drop()` returns — never detaching schema cleanup onto the test runtime.
#[cfg(feature = "postgres")]
pub struct PostgresSchemaFixture {
    schema_name: String,
    pool: DatabasePool<rume_data::persistence::PostgresBackend>,
    admin_pool: Option<DatabasePool<rume_data::persistence::PostgresBackend>>,
    closed: bool,
}

#[cfg(feature = "postgres")]
struct SchemaCreationGuard {
    admin_pool: Option<DatabasePool<rume_data::persistence::PostgresBackend>>,
    schema_name: String,
}

#[cfg(feature = "postgres")]
impl SchemaCreationGuard {
    fn disarm(mut self) {
        self.admin_pool = None;
    }
}

#[cfg(feature = "postgres")]
impl Drop for SchemaCreationGuard {
    fn drop(&mut self) {
        if let Some(admin) = self.admin_pool.take() {
            drop_schema_sync(admin, &self.schema_name);
        }
    }
}

#[cfg(feature = "postgres")]
fn drop_schema_sync(admin: DatabasePool<rume_data::persistence::PostgresBackend>, schema: &str) {
    let terminate_sql = format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE pid <> pg_backend_pid() AND (application_name = '{schema}' OR pid IN (\
         SELECT l.pid FROM pg_locks l \
         JOIN pg_class c ON l.relation = c.oid \
         JOIN pg_namespace n ON c.relnamespace = n.oid \
         WHERE n.nspname = '{schema}'))"
    );
    let drop_sql = format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE");
    let timeout = std::time::Duration::from_secs(5);
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            // Why: Multi-thread Tokio lets `block_in_place` block this thread while other
            // worker threads keep driving `admin`'s existing socket reactor.
            tokio::task::block_in_place(|| {
                let _ = handle.block_on(tokio::time::timeout(timeout, async {
                    let _ = admin.backend().query_scalar(&terminate_sql).await;
                    let _ = admin.backend().execute(&drop_sql).await;
                }));
            });
        }
        _ => {
            // Why: On `current_thread` runtimes (all `containers/postgres.rs` tests) or
            // outside Tokio, `.join()`ing over `admin_pool`'s outer-reactor sockets would
            // halt `epoll_wait` and deadlock, while `handle.spawn` detaches schema deletion
            // from the test lifetime so runtime shutdown can discard it before completion.
            // Clone `DatabaseConfig` (1 conn, 0 min) into a fresh `PostgresBackend` on an
            // isolated helper thread's runtime, terminate any lingering server backends for
            // this schema (such as an uncommitted transaction dropped immediately prior
            // without an intervening `.await`), and execute `DROP SCHEMA ... CASCADE`
            // synchronously before `drop()` returns.
            let mut drop_cfg = admin.config().clone();
            drop_cfg.max_connections = 1;
            drop_cfg.min_connections = 0;
            drop(admin);
            let _ = std::thread::spawn(move || {
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    rt.block_on(async move {
                        let _ = tokio::time::timeout(timeout, async {
                            if let Ok(backend) =
                                rume_data::persistence::PostgresBackend::connect(&drop_cfg).await
                            {
                                let _ = backend.query_scalar(&terminate_sql).await;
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

#[cfg(feature = "postgres")]
impl PostgresSchemaFixture {
    /// Creates a unique schema in the target PostgreSQL instance and returns a pool scoped to that schema.
    pub async fn create(
        admin_pool: &DatabasePool<rume_data::persistence::PostgresBackend>,
    ) -> Result<Self, PersistenceError> {
        let schema_name = format!("test_{}", uuid::Uuid::new_v4().simple());

        admin_pool
            .backend()
            .execute(&format!("CREATE SCHEMA \"{schema_name}\""))
            .await?;

        // Why: Install a cleanup guard immediately after `CREATE SCHEMA` so that if
        // connecting the scoped pool fails or this future is cancelled, the newly
        // created schema is still dropped synchronously rather than leaked.
        let guard = SchemaCreationGuard {
            admin_pool: Some(admin_pool.clone()),
            schema_name: schema_name.clone(),
        };

        let mut config = admin_pool.config().clone();
        config.url = scoped_schema_url(&config.url, &schema_name)?;
        let backend = rume_data::persistence::PostgresBackend::connect(&config).await?;
        let pool = DatabasePool::new(backend, config);

        guard.disarm();

        Ok(Self {
            schema_name,
            pool,
            admin_pool: Some(admin_pool.clone()),
            closed: false,
        })
    }

    /// Returns the schema name created for this test run.
    pub fn schema_name(&self) -> &str {
        &self.schema_name
    }

    /// Returns a reference to the pool scoped to this test's isolated schema.
    pub fn pool(&self) -> &DatabasePool<rume_data::persistence::PostgresBackend> {
        &self.pool
    }

    /// Begins an isolated transaction wrapped in a [`TestTransactionFixture`].
    pub async fn begin_test_tx(
        &self,
    ) -> Result<TestTransactionFixture<rume_data::persistence::PostgresTransaction>, PersistenceError>
    {
        let tx = self.pool.backend().begin_transaction().await?;
        Ok(TestTransactionFixture::new(tx))
    }

    /// Explicitly drains the pool and drops the schema, returning any cleanup errors to the test runner.
    pub async fn close(mut self) -> Result<(), PersistenceError> {
        // Why: SQLx `Pool::close()` waits indefinitely if a transaction returned by
        // `begin_test_tx()` is still alive. Bound the drain so `close()` returns a timeout
        // error instead of hanging, leaving `self.closed == false` so `Drop` still terminates
        // lingering server backends and drops the schema.
        tokio::time::timeout(std::time::Duration::from_secs(5), self.pool.close_async())
            .await
            .map_err(|e| {
                PersistenceError::ConnectionFailed(format!(
                    "timed out draining pool for schema '{}' (is a transaction still open?): {e}",
                    self.schema_name
                ))
            })?;
        if let Some(admin) = self.admin_pool.as_ref() {
            admin
                .backend()
                .execute(&format!(
                    "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                    self.schema_name
                ))
                .await?;
        }
        // Why: Mark closed and release `admin_pool` only after `DROP SCHEMA` succeeds
        // so that if `DROP SCHEMA` fails or `close()` is cancelled, `Drop` still runs
        // its fallback cleanup.
        self.closed = true;
        self.admin_pool = None;
        Ok(())
    }
}

#[cfg(feature = "postgres")]
impl std::ops::Deref for PostgresSchemaFixture {
    type Target = DatabasePool<rume_data::persistence::PostgresBackend>;
    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

#[cfg(feature = "postgres")]
impl std::fmt::Debug for PostgresSchemaFixture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresSchemaFixture")
            .field("schema_name", &self.schema_name)
            .field("closed", &self.closed)
            .finish()
    }
}

/// Adds `application_name` and `search_path` to a PostgreSQL URL without
/// discarding existing query parameters or the fragment.
fn scoped_schema_url(base_url: &str, schema_name: &str) -> Result<String, PersistenceError> {
    let mut scoped = url::Url::parse(base_url)
        .map_err(|e| PersistenceError::ConnectionFailed(format!("invalid database URL: {e}")))?;
    let existing_options = scoped
        .query_pairs()
        .find(|(key, _)| key == "options")
        .map(|(_, value)| value.into_owned());
    let options = match existing_options {
        Some(options) if !options.trim().is_empty() => {
            format!("{options} -csearch_path={schema_name}")
        }
        _ => format!("-csearch_path={schema_name}"),
    };
    let retained: Vec<(String, String)> = scoped
        .query_pairs()
        .filter(|(key, _)| key != "options" && key != "application_name")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    scoped.set_query(None);
    {
        let mut query = scoped.query_pairs_mut();
        for (key, value) in retained {
            query.append_pair(&key, &value);
        }
        query.append_pair("application_name", schema_name);
        query.append_pair("options", &options);
    }
    Ok(scoped.to_string())
}

#[cfg(feature = "postgres")]
impl Drop for PostgresSchemaFixture {
    fn drop(&mut self) {
        if !self.closed
            && let Some(admin) = self.admin_pool.take()
        {
            drop_schema_sync(admin, &self.schema_name);
        }
    }
}

#[cfg(all(test, feature = "postgres"))]
mod url_tests {
    use super::*;

    #[test]
    fn scoped_url_preserves_existing_query_and_fragment() {
        let url = scoped_schema_url(
            "postgres://user:pass@localhost:5432/app?sslmode=disable&application_name=old&options=-c%20statement_timeout%3D5s#frag",
            "test_abc",
        )
        .expect("url");
        let parsed = url::Url::parse(&url).expect("parse");
        assert_eq!(parsed.fragment(), Some("frag"));
        let pairs: std::collections::BTreeMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("sslmode").map(String::as_str), Some("disable"));
        assert_eq!(
            pairs.get("application_name").map(String::as_str),
            Some("test_abc")
        );
        assert_eq!(
            pairs.get("options").map(String::as_str),
            Some("-c statement_timeout=5s -csearch_path=test_abc")
        );
    }

    #[test]
    fn scoped_url_adds_query_when_absent() {
        let url = scoped_schema_url("postgres://localhost/app", "test_x").expect("url");
        assert!(url.contains("application_name=test_x"));
        assert!(url.contains("options=-csearch_path%3Dtest_x"));
    }
}
