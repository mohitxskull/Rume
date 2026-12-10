//! Declarative test harness coordinating database pools, lifecycle hooks, outbox relays, and router integration.

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use super::app::TestApp;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use axum::body::Body;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
use axum::http::Response;

/// Declarative, fluent test harness coordinating database pools, lifecycle hooks, outbox relays, and test app routing.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub struct RumeTestHarness<B: rume_data::persistence::DatabaseBackend, O = ()> {
    /// Active database pool configured for testing.
    pub pool: rume_data::persistence::DatabasePool<B>,
    /// Optional test app for issuing simulated HTTP requests.
    pub app: Option<TestApp>,
    outbox: O,
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl<B: rume_data::persistence::DatabaseBackend> RumeTestHarness<B> {
    /// Creates a test harness around an existing database pool.
    pub fn new(pool: rume_data::persistence::DatabasePool<B>) -> Self {
        Self::new_with_outbox(pool, ())
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl<B: rume_data::persistence::DatabaseBackend, O> RumeTestHarness<B, O> {
    /// Creates a test harness around an existing database pool.
    pub fn new_with_outbox(pool: rume_data::persistence::DatabasePool<B>, outbox: O) -> Self {
        Self {
            pool,
            app: None,
            outbox,
        }
    }

    /// Attaches an Axum router to the test harness.
    pub fn with_router(mut self, router: axum::Router<()>) -> Self {
        self.app = Some(TestApp::new(router));
        self
    }

    /// Returns a reference to the active test app, panicking if no router was configured.
    pub fn app(&self) -> &TestApp {
        self.app
            .as_ref()
            .expect("no router configured on test harness")
    }

    /// Executes a SQL statement directly against the test harness database pool.
    pub async fn execute(
        &self,
        stmt: &str,
    ) -> Result<u64, rume_data::persistence::PersistenceError> {
        self.pool.backend().execute(stmt).await
    }

    /// Evaluates a scalar query directly against the test harness database pool.
    pub async fn query_scalar(
        &self,
        query: &str,
    ) -> Result<Option<String>, rume_data::persistence::PersistenceError> {
        self.pool.backend().query_scalar(query).await
    }

    /// Issue a GET request via the attached test app.
    pub async fn get(&self, uri: &str) -> Response<Body> {
        self.app().get(uri).await
    }

    /// Issue a POST JSON request via the attached test app.
    pub async fn post_json(&self, uri: &str, body: impl Into<String>) -> Response<Body> {
        self.app().post_json(uri, body).await
    }

    /// Automatically applies pending core migrations if auto_migrate is enabled.
    pub async fn auto_migrate(&self) -> Result<(), rume_data::persistence::PersistenceError> {
        self.pool.apply_auto_migrations_core().await?;
        Ok(())
    }

    /// Applies the core Rume migrations unconditionally (outbox, jobs, locks,
    /// leader election, and audit tables), regardless of `auto_migrate`.
    pub async fn migrate_core(
        &self,
    ) -> Result<rume_data::persistence::MigrationSummary, rume_data::persistence::PersistenceError>
    {
        use rume_data::persistence::migration::{Migrator, audit_migrations, core_migrations};

        let dialect = self.pool.backend().dialect();
        let migrator = Migrator::new()
            .add_migrations(core_migrations(dialect))
            .add_migrations(audit_migrations(dialect));
        self.migrate(&migrator).await
    }

    /// Applies every pending migration in `migrator` unconditionally.
    pub async fn migrate(
        &self,
        migrator: &rume_data::persistence::Migrator,
    ) -> Result<rume_data::persistence::MigrationSummary, rume_data::persistence::PersistenceError>
    {
        migrator.run_pending(self.pool.backend()).await
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl<B> RumeTestHarness<B>
where
    B: rume_data::persistence::DatabaseBackend + rume_messaging::outbox::OutboxRepository,
{
    /// Attaches a capturing outbox relay to the test harness.
    pub fn with_outbox<F, Fut>(self, dispatcher: F) -> RumeTestHarness<B, TestOutbox<B>>
    where
        F: Fn(&rume_messaging::outbox::OutboxMessage) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), rume_messaging::outbox::OutboxError>>
            + Send
            + 'static,
    {
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = std::sync::Arc::clone(&captured);
        let relay = rume_messaging::outbox::OutboxRelay::new(
            std::sync::Arc::new(self.pool.clone()),
            move |message: &rume_messaging::outbox::OutboxMessage| {
                capture
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(message.clone());
                dispatcher(message)
            },
        );
        RumeTestHarness {
            pool: self.pool,
            app: self.app,
            outbox: TestOutbox {
                relay: std::sync::Arc::new(relay),
                captured,
            },
        }
    }
}

/// Capturing outbox relay attached to a [`RumeTestHarness`].
pub struct TestOutbox<B>
where
    B: rume_data::persistence::DatabaseBackend + rume_messaging::outbox::OutboxRepository,
{
    relay: std::sync::Arc<
        rume_messaging::outbox::OutboxRelay<rume_data::persistence::DatabasePool<B>>,
    >,
    captured: std::sync::Arc<std::sync::Mutex<Vec<rume_messaging::outbox::OutboxMessage>>>,
}

impl<B> std::fmt::Debug for TestOutbox<B>
where
    B: rume_data::persistence::DatabaseBackend + rume_messaging::outbox::OutboxRepository,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestOutbox")
            .field(
                "captured",
                &self.captured.lock().map(|c| c.len()).unwrap_or(0),
            )
            .finish()
    }
}

impl<B> TestOutbox<B>
where
    B: rume_data::persistence::DatabaseBackend + rume_messaging::outbox::OutboxRepository,
{
    /// Returns the underlying relay.
    pub fn relay(
        &self,
    ) -> &std::sync::Arc<rume_messaging::outbox::OutboxRelay<rume_data::persistence::DatabasePool<B>>>
    {
        &self.relay
    }

    /// Polls the outbox until empty and returns the dispatched messages.
    pub async fn drain_and_capture(
        &self,
    ) -> Result<Vec<rume_messaging::outbox::OutboxMessage>, rume_messaging::outbox::OutboxError>
    {
        self.captured
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        loop {
            let result = self.relay.poll_and_dispatch(100).await?;
            if result.total_processed() == 0 {
                break;
            }
        }
        Ok(self
            .captured
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone())
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl<B> RumeTestHarness<B, TestOutbox<B>>
where
    B: rume_data::persistence::DatabaseBackend + rume_messaging::outbox::OutboxRepository,
{
    /// Returns whether an outbox relay is configured (always true).
    pub fn has_outbox(&self) -> bool {
        true
    }

    /// Returns the attached outbox.
    pub fn outbox(&self) -> &TestOutbox<B> {
        &self.outbox
    }
}

#[cfg(feature = "sqlite")]
impl RumeTestHarness<rume_data::persistence::SqliteBackend> {
    /// Builds an in-memory SQLite test harness with an initialized pool.
    pub async fn in_memory() -> Result<Self, rume_data::persistence::PersistenceError> {
        let backend = rume_data::persistence::SqliteBackend::in_memory().await?;
        let config =
            rume_data::persistence::DatabaseConfig::new("memory://test").with_auto_migrate(true);
        let pool = rume_data::persistence::DatabasePool::new(backend, config);
        Ok(Self::new(pool))
    }
}

#[cfg(feature = "postgres")]
impl RumeTestHarness<rume_data::persistence::PostgresBackend> {
    /// Builds a PostgreSQL test harness wrapping the provided pool.
    pub fn postgres(
        pool: rume_data::persistence::DatabasePool<rume_data::persistence::PostgresBackend>,
    ) -> Self {
        Self::new(pool)
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::get;

    #[tokio::test]
    async fn in_memory_auto_migrate_creates_core_tables() {
        let harness = RumeTestHarness::in_memory()
            .await
            .expect("in-memory harness init");
        harness.auto_migrate().await.expect("core migrations apply");

        // `rume_outbox` is created by the core migration set; querying it proves
        // the schema exists rather than silently returning `None`.
        let count = harness
            .query_scalar("SELECT COUNT(*) FROM rume_outbox")
            .await
            .expect("rume_outbox exists");
        assert_eq!(count.as_deref(), Some("0"));
    }

    #[tokio::test]
    async fn test_rume_test_harness_in_memory_lifecycle() {
        let router = axum::Router::new().route("/ping", get(|| async { "pong" }));
        let harness = RumeTestHarness::in_memory()
            .await
            .expect("in-memory harness init")
            .with_router(router)
            .with_outbox(|_msg| async { Ok(()) });

        let resp = harness.get("/ping").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(TestApp::body_text(resp).await, "pong");

        // Execute query on harness pool
        let res = harness.execute("CREATE TABLE test_harness (id INT);").await;
        assert!(res.is_ok());

        assert!(harness.has_outbox());

        use rume_messaging::outbox::{OutboxMessage, OutboxRepository};
        harness.auto_migrate().await.expect("core migrations");
        harness
            .pool
            .backend()
            .save(OutboxMessage::new("m-1", "test.event", vec![1, 2]))
            .await
            .expect("save outbox message");
        let captured = harness.outbox().drain_and_capture().await.expect("drain");
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].id, "m-1");
    }
}
