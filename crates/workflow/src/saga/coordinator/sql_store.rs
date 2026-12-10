//! SQL-backed durable [`SagaStore`] over any [`DatabaseBackend`].

use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use rume_data::coordination::lock::conservative_lease_deadline;
use rume_data::persistence::backend::{DatabaseBackend, DbValue};
use rume_data::persistence::migration::{Migration, Migrator};
use rume_data::persistence::{DbRow, PersistenceError};
use rume_foundation::sql::SqlDialect;

use super::BoxFuture;
use super::store::{SagaRecord, SagaStatus, SagaStore};
use crate::saga::error::SagaError;

/// Object-safe subset of [`DatabaseBackend`] used by [`SqlSagaStore`].
///
/// Why: `DatabaseBackend` has an associated transaction type, so it cannot be
/// stored as a trait object. The saga store never opens an explicit transaction
/// (each CAS/claim statement is atomic on its own), so this narrower executor is
/// all it needs. The blanket implementation below keeps the store generic over
/// any backend.
trait SagaSqlExecutor: Debug + Send + Sync {
    fn sql_dialect(&self) -> SqlDialect;

    fn execute_sql(
        &self,
        statement: &'static str,
        params: Vec<DbValue>,
    ) -> BoxFuture<'_, Result<u64, PersistenceError>>;

    fn fetch_optional_sql(
        &self,
        statement: &'static str,
        params: Vec<DbValue>,
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>>;

    fn fetch_all_sql(
        &self,
        statement: &'static str,
        params: Vec<DbValue>,
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>>;
}

impl<B: DatabaseBackend> SagaSqlExecutor for B {
    fn sql_dialect(&self) -> SqlDialect {
        DatabaseBackend::dialect(self)
    }

    fn execute_sql(
        &self,
        statement: &'static str,
        params: Vec<DbValue>,
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        Box::pin(async move { DatabaseBackend::execute_params(self, statement, &params).await })
    }

    fn fetch_optional_sql(
        &self,
        statement: &'static str,
        params: Vec<DbValue>,
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        Box::pin(async move { DatabaseBackend::fetch_optional(self, statement, &params).await })
    }

    fn fetch_all_sql(
        &self,
        statement: &'static str,
        params: Vec<DbValue>,
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        Box::pin(async move { DatabaseBackend::fetch_all(self, statement, &params).await })
    }
}

fn storage_err(saga_id: Option<&str>, err: impl std::fmt::Display) -> SagaError {
    SagaError::Storage {
        saga_id: saga_id.map(str::to_string),
        message: err.to_string(),
    }
}

fn serialize_record(record: &SagaRecord) -> Result<(String, String, String), SagaError> {
    let id = Some(record.saga_id.as_str());
    let status_json = serde_json::to_string(&record.status).map_err(|e| storage_err(id, e))?;
    let completed_json =
        serde_json::to_string(&record.completed_steps).map_err(|e| storage_err(id, e))?;
    let compensated_json =
        serde_json::to_string(&record.compensated_steps).map_err(|e| storage_err(id, e))?;
    Ok((status_json, completed_json, compensated_json))
}

fn decode_record(row: &DbRow) -> Result<SagaRecord, SagaError> {
    let saga_id: String = row.get("saga_id").map_err(|e| storage_err(None, e))?;
    let saga_name: String = row
        .get("saga_name")
        .map_err(|e| storage_err(Some(&saga_id), e))?;
    let status_json: String = row
        .get("status_json")
        .map_err(|e| storage_err(Some(&saga_id), e))?;
    let completed_json: String = row
        .get("completed_steps_json")
        .map_err(|e| storage_err(Some(&saga_id), e))?;
    let compensated_json: String = row
        .get("compensated_steps_json")
        .map_err(|e| storage_err(Some(&saga_id), e))?;
    let updated_at: i64 = row
        .get("updated_at")
        .map_err(|e| storage_err(Some(&saga_id), e))?;
    let version: i64 = row
        .get("version")
        .map_err(|e| storage_err(Some(&saga_id), e))?;
    let tenant_id: Option<String> = row
        .get("tenant_id")
        .map_err(|e| storage_err(Some(&saga_id), e))?;

    let status: SagaStatus =
        serde_json::from_str(&status_json).map_err(|e| storage_err(Some(&saga_id), e))?;
    let completed_steps: Vec<String> =
        serde_json::from_str(&completed_json).map_err(|e| storage_err(Some(&saga_id), e))?;
    let compensated_steps: Vec<String> =
        serde_json::from_str(&compensated_json).map_err(|e| storage_err(Some(&saga_id), e))?;
    Ok(SagaRecord {
        saga_id,
        saga_name,
        status,
        completed_steps,
        compensated_steps,
        updated_at: updated_at.max(0) as u64,
        version: version.max(0) as u64,
        tenant_id,
    })
}

fn parse_row(row: &DbRow) -> Result<SagaRecord, SagaError> {
    decode_record(row)
}

fn ttl_millis(ttl: Duration) -> i64 {
    // Why: the SQL computes `now_ms + ttl`, so a ttl near `i64::MAX` would overflow BIGINT.
    i64::try_from(conservative_lease_deadline(ttl).0)
        .unwrap_or(i64::MAX)
        .min(i64::MAX / 2)
}

fn terminal_param(dialect: SqlDialect, is_terminal: bool) -> DbValue {
    // Why: each backend's `is_terminal` column has its own type (BOOLEAN,
    // TINYINT, INTEGER) and the former enum arms bound it accordingly.
    match dialect {
        SqlDialect::Postgres => DbValue::from(is_terminal),
        SqlDialect::MySql => DbValue::from(i8::from(is_terminal)),
        SqlDialect::Sqlite => DbValue::from(i32::from(is_terminal)),
    }
}

/// Per-dialect SQL used by [`SqlSagaStore`].
#[derive(Clone, Copy)]
struct SagaSql {
    schema: &'static str,
    tenant_migration: &'static str,
    insert: &'static str,
    update_cas: &'static str,
    load: &'static str,
    list_incomplete: &'static str,
    acquire_claim: &'static str,
    renew_claim: &'static str,
    release_claim: &'static str,
}

impl SagaSql {
    fn for_dialect(dialect: SqlDialect) -> Self {
        match dialect {
            SqlDialect::Postgres => Self {
                schema: crate::sql::PG_SAGA_SCHEMA,
                tenant_migration: crate::sql::PG_SAGA_TENANT_MIGRATION,
                insert: crate::sql::PG_SAGA_INSERT,
                update_cas: crate::sql::PG_SAGA_UPDATE_CAS,
                load: crate::sql::PG_SAGA_LOAD,
                list_incomplete: crate::sql::PG_SAGA_LIST_INCOMPLETE,
                acquire_claim: crate::sql::PG_SAGA_ACQUIRE_CLAIM,
                renew_claim: crate::sql::PG_SAGA_RENEW_CLAIM,
                release_claim: crate::sql::PG_SAGA_RELEASE_CLAIM,
            },
            SqlDialect::MySql => Self {
                schema: crate::sql::MYSQL_SAGA_SCHEMA,
                tenant_migration: crate::sql::MYSQL_SAGA_TENANT_MIGRATION,
                insert: crate::sql::MYSQL_SAGA_INSERT,
                update_cas: crate::sql::MYSQL_SAGA_UPDATE_CAS,
                load: crate::sql::MYSQL_SAGA_LOAD,
                list_incomplete: crate::sql::MYSQL_SAGA_LIST_INCOMPLETE,
                acquire_claim: crate::sql::MYSQL_SAGA_ACQUIRE_CLAIM,
                renew_claim: crate::sql::MYSQL_SAGA_RENEW_CLAIM,
                release_claim: crate::sql::MYSQL_SAGA_RELEASE_CLAIM,
            },
            SqlDialect::Sqlite => Self {
                schema: crate::sql::SQLITE_SAGA_SCHEMA,
                tenant_migration: crate::sql::SQLITE_SAGA_TENANT_MIGRATION,
                insert: crate::sql::SQLITE_SAGA_INSERT,
                update_cas: crate::sql::SQLITE_SAGA_UPDATE_CAS,
                load: crate::sql::SQLITE_SAGA_LOAD,
                list_incomplete: crate::sql::SQLITE_SAGA_LIST_INCOMPLETE,
                acquire_claim: crate::sql::SQLITE_SAGA_ACQUIRE_CLAIM,
                renew_claim: crate::sql::SQLITE_SAGA_RENEW_CLAIM,
                release_claim: crate::sql::SQLITE_SAGA_RELEASE_CLAIM,
            },
        }
    }
}

/// Migration identifier for the saga table.
pub const SAGA_MIGRATION_ID: &str = "20261204_105_rume_sagas";

/// Migration identifier for the additive saga tenant column.
pub const SAGA_TENANT_MIGRATION_ID: &str = "20261206_003_rume_sagas_tenant";

/// Returns the saga schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    let sql = SagaSql::for_dialect(dialect);
    vec![
        Migration::from_sql(SAGA_MIGRATION_ID, "Initialize Rume sagas table", sql.schema),
        Migration::from_sql(
            SAGA_TENANT_MIGRATION_ID,
            "Add tenant_id to Rume sagas table",
            sql.tenant_migration,
        ),
    ]
}

/// Durable SQL-backed [`SagaStore`] with atomic CAS and lease-fenced execution claims.
#[derive(Debug, Clone)]
pub struct SqlSagaStore {
    executor: Arc<dyn SagaSqlExecutor>,
    claim_ttl: Duration,
}

impl SqlSagaStore {
    /// Creates a SQLite-backed saga store with a 60-second default claim lease TTL.
    #[cfg(feature = "sqlite")]
    pub fn sqlite(pool: rume_data::sql::SqlitePool) -> Self {
        Self::from_database_backend(rume_data::persistence::SqliteBackend::from_pool(pool))
    }

    /// Runs the saga migrations and creates a SQLite-backed saga store.
    #[cfg(feature = "sqlite")]
    pub async fn sqlite_migrated(pool: rume_data::sql::SqlitePool) -> Result<Self, SagaError> {
        Self::from_migrated_backend(rume_data::persistence::SqliteBackend::from_pool(pool)).await
    }

    /// Creates a PostgreSQL-backed saga store with a 60-second default claim lease TTL.
    #[cfg(feature = "postgres")]
    pub fn postgres(pool: rume_data::sql::PgPool) -> Self {
        Self::from_database_backend(rume_data::persistence::PostgresBackend::from_pool(pool))
    }

    /// Runs the saga migrations and creates a PostgreSQL-backed saga store.
    #[cfg(feature = "postgres")]
    pub async fn postgres_migrated(pool: rume_data::sql::PgPool) -> Result<Self, SagaError> {
        Self::from_migrated_backend(rume_data::persistence::PostgresBackend::from_pool(pool)).await
    }

    /// Creates a MySQL-backed saga store with a 60-second default claim lease TTL.
    #[cfg(feature = "mysql")]
    pub fn mysql(pool: rume_data::sql::MySqlPool) -> Self {
        Self::from_database_backend(rume_data::persistence::MysqlBackend::from_pool(pool))
    }

    /// Runs the saga migrations and creates a MySQL-backed saga store.
    #[cfg(feature = "mysql")]
    pub async fn mysql_migrated(pool: rume_data::sql::MySqlPool) -> Result<Self, SagaError> {
        Self::from_migrated_backend(rume_data::persistence::MysqlBackend::from_pool(pool)).await
    }

    async fn from_migrated_backend<B: DatabaseBackend>(backend: B) -> Result<Self, SagaError> {
        Migrator::new()
            .add_migrations(migrations(backend.dialect()))
            .run_pending_backend(&backend)
            .await
            .map_err(|e| storage_err(None, e))?;
        Ok(Self::from_database_backend(backend))
    }

    /// Wraps an already-configured [`DatabaseBackend`] without running migrations.
    ///
    /// Prefer the `*_migrated` constructors when the saga schema may not exist yet.
    pub fn from_database_backend<B: DatabaseBackend>(backend: B) -> Self {
        Self {
            executor: Arc::new(backend),
            claim_ttl: Duration::from_secs(60),
        }
    }

    /// Configures the execution claim lease TTL.
    pub fn with_claim_ttl(mut self, ttl: Duration) -> Self {
        self.claim_ttl = ttl;
        self
    }

    fn params_insert(&self, values: &SaveParams<'_>) -> Vec<DbValue> {
        let dialect = self.executor.sql_dialect();
        let mut params = vec![
            DbValue::from(values.record.saga_id.as_str()),
            DbValue::from(values.record.saga_name.as_str()),
            DbValue::from(values.status_json),
            DbValue::from(values.completed_json),
            DbValue::from(values.compensated_json),
            terminal_param(dialect, values.is_terminal),
            DbValue::from(values.updated_at),
            DbValue::from(values.claim_token),
        ];
        // Why: MySQL's positional `?` binds `claim_token` twice (column value and
        // `CASE WHEN ? IS NOT NULL`), then `ttl_ms`; PG/SQLite bind it once.
        if dialect == SqlDialect::MySql {
            params.push(DbValue::from(values.claim_token));
        }
        params.push(DbValue::from(ttl_millis(self.claim_ttl)));
        params.push(DbValue::from(values.record.tenant_id.as_deref()));
        params
    }

    fn params_update_cas(&self, values: &SaveParams<'_>) -> Vec<DbValue> {
        let dialect = self.executor.sql_dialect();
        match dialect {
            SqlDialect::Postgres | SqlDialect::Sqlite => vec![
                DbValue::from(values.record.saga_id.as_str()),
                DbValue::from(values.record.saga_name.as_str()),
                DbValue::from(values.status_json),
                DbValue::from(values.completed_json),
                DbValue::from(values.compensated_json),
                terminal_param(dialect, values.is_terminal),
                DbValue::from(values.updated_at),
                DbValue::from(values.expected_version),
                DbValue::from(values.claim_token),
                DbValue::from(values.record.tenant_id.as_deref()),
            ],
            SqlDialect::MySql => vec![
                DbValue::from(values.record.saga_name.as_str()),
                DbValue::from(values.status_json),
                DbValue::from(values.completed_json),
                DbValue::from(values.compensated_json),
                terminal_param(dialect, values.is_terminal),
                DbValue::from(values.updated_at),
                DbValue::from(values.record.saga_id.as_str()),
                DbValue::from(values.expected_version),
                DbValue::from(values.claim_token),
                DbValue::from(values.claim_token),
                // Why three: MySQL binds `?` once per textual occurrence
                // (`IS NOT NULL`, `claim_token = ?`, `IS NULL`).
                DbValue::from(values.claim_token),
                DbValue::from(values.record.tenant_id.as_deref()),
            ],
        }
    }
}

/// Borrowed inputs shared by the insert and CAS parameter builders.
struct SaveParams<'a> {
    record: &'a SagaRecord,
    status_json: &'a str,
    completed_json: &'a str,
    compensated_json: &'a str,
    is_terminal: bool,
    updated_at: i64,
    expected_version: i64,
    claim_token: Option<&'a str>,
}

impl SagaStore for SqlSagaStore {
    fn save_record_cas(
        &self,
        record: &SagaRecord,
        expected_version: u64,
    ) -> BoxFuture<'_, Result<(), SagaError>> {
        self.save_record_cas_with_claim(record, expected_version, None)
    }

    fn save_record_cas_with_claim(
        &self,
        record: &SagaRecord,
        expected_version: u64,
        claim_token: Option<&str>,
    ) -> BoxFuture<'_, Result<(), SagaError>> {
        let record = record.clone();
        let claim_token = claim_token.map(str::to_string);
        Box::pin(async move {
            let (status_json, completed_json, compensated_json) = serialize_record(&record)?;
            let is_terminal = record.status.is_terminal();
            let updated_at = i64::try_from(record.updated_at).unwrap_or(i64::MAX);
            let expected_ver = i64::try_from(expected_version).unwrap_or(i64::MAX);
            let sql = SagaSql::for_dialect(self.executor.sql_dialect());
            let values = SaveParams {
                record: &record,
                status_json: &status_json,
                completed_json: &completed_json,
                compensated_json: &compensated_json,
                is_terminal,
                updated_at,
                expected_version: expected_ver,
                claim_token: claim_token.as_deref(),
            };

            let rows_affected = if expected_version == 0 {
                self.executor
                    .execute_sql(sql.insert, self.params_insert(&values))
                    .await
                    .map_err(|e| storage_err(Some(&record.saga_id), e))?
            } else {
                self.executor
                    .execute_sql(sql.update_cas, self.params_update_cas(&values))
                    .await
                    .map_err(|e| storage_err(Some(&record.saga_id), e))?
            };

            if rows_affected == 0 {
                let message = if claim_token.is_some() && expected_version > 0 {
                    format!("saga version or claim conflict: expected version {expected_version}")
                } else {
                    format!("saga version conflict: expected version {expected_version}")
                };
                return Err(SagaError::Storage {
                    saga_id: Some(record.saga_id),
                    message,
                });
            }
            Ok(())
        })
    }

    fn create_and_claim_record<'a>(
        &'a self,
        record: &'a SagaRecord,
    ) -> BoxFuture<'a, Result<String, SagaError>> {
        let token = rume_foundation::id::uuid_v4().to_string();
        Box::pin(async move {
            self.save_record_cas_with_claim(record, 0, Some(&token))
                .await?;
            Ok(token)
        })
    }

    fn load_record(&self, saga_id: &str) -> BoxFuture<'_, Result<Option<SagaRecord>, SagaError>> {
        let saga_id = saga_id.to_string();
        Box::pin(async move {
            let sql = SagaSql::for_dialect(self.executor.sql_dialect());
            let row = self
                .executor
                .fetch_optional_sql(sql.load, vec![DbValue::from(saga_id.as_str())])
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;
            row.as_ref().map(parse_row).transpose()
        })
    }

    fn list_incomplete(&self) -> BoxFuture<'_, Result<Vec<SagaRecord>, SagaError>> {
        Box::pin(async move {
            let sql = SagaSql::for_dialect(self.executor.sql_dialect());
            let rows = self
                .executor
                .fetch_all_sql(sql.list_incomplete, Vec::new())
                .await
                .map_err(|e| storage_err(None, e))?;
            rows.iter().map(parse_row).collect()
        })
    }

    fn try_acquire_execution(&self, saga_id: &str) -> BoxFuture<'_, Result<String, SagaError>> {
        let saga_id = saga_id.to_string();
        Box::pin(async move {
            let token = rume_foundation::id::uuid_v4().to_string();
            let dialect = self.executor.sql_dialect();
            let sql = SagaSql::for_dialect(dialect);
            let params = match dialect {
                SqlDialect::Postgres | SqlDialect::Sqlite => vec![
                    DbValue::from(saga_id.as_str()),
                    DbValue::from(token.as_str()),
                    DbValue::from(ttl_millis(self.claim_ttl)),
                ],
                // Why: MySQL positional `?` binds `claim_token`, `ttl_ms`, then `saga_id`.
                SqlDialect::MySql => vec![
                    DbValue::from(token.as_str()),
                    DbValue::from(ttl_millis(self.claim_ttl)),
                    DbValue::from(saga_id.as_str()),
                ],
            };
            let rows_affected = self
                .executor
                .execute_sql(sql.acquire_claim, params)
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;

            if rows_affected == 0 {
                return Err(SagaError::Storage {
                    saga_id: Some(saga_id),
                    message: "saga execution already claimed by another worker".into(),
                });
            }
            Ok(token)
        })
    }

    fn renew_execution(
        &self,
        saga_id: &str,
        claim_token: &str,
    ) -> BoxFuture<'_, Result<bool, SagaError>> {
        let saga_id = saga_id.to_string();
        let claim_token = claim_token.to_string();
        Box::pin(async move {
            let dialect = self.executor.sql_dialect();
            let sql = SagaSql::for_dialect(dialect);
            let params = match dialect {
                SqlDialect::Postgres | SqlDialect::Sqlite => vec![
                    DbValue::from(saga_id.as_str()),
                    DbValue::from(claim_token.as_str()),
                    DbValue::from(ttl_millis(self.claim_ttl)),
                ],
                // Why: MySQL positional `?` binds `ttl_ms`, `saga_id`, then `claim_token`.
                SqlDialect::MySql => vec![
                    DbValue::from(ttl_millis(self.claim_ttl)),
                    DbValue::from(saga_id.as_str()),
                    DbValue::from(claim_token.as_str()),
                ],
            };
            let rows_affected = self
                .executor
                .execute_sql(sql.renew_claim, params)
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;
            Ok(rows_affected > 0)
        })
    }

    fn claim_ttl(&self) -> Option<Duration> {
        Some(self.claim_ttl)
    }

    fn release_execution(
        &self,
        saga_id: &str,
        claim_token: &str,
    ) -> BoxFuture<'_, Result<(), SagaError>> {
        let saga_id = saga_id.to_string();
        let claim_token = claim_token.to_string();
        Box::pin(async move {
            let sql = SagaSql::for_dialect(self.executor.sql_dialect());
            self.executor
                .execute_sql(
                    sql.release_claim,
                    vec![
                        DbValue::from(saga_id.as_str()),
                        DbValue::from(claim_token.as_str()),
                    ],
                )
                .await
                .map_err(|e| storage_err(Some(&saga_id), e))?;
            Ok(())
        })
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::saga::coordinator::store::SagaStatus;

    async fn sqlite_store() -> (rume_data::sql::SqlitePool, SqlSagaStore) {
        let pool = rume_data::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("connect sqlite::memory:");
        let store = SqlSagaStore::sqlite_migrated(pool.clone())
            .await
            .expect("init_schema");
        (pool, store)
    }

    #[tokio::test]
    async fn sql_saga_store_enforces_cas_and_recovers_incomplete_sagas() {
        let (pool, store) = sqlite_store().await;
        let rec1 = SagaRecord {
            saga_id: "saga-1".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Running {
                current_step: "reserve".into(),
            },
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 100,
            version: 1,
            tenant_id: None,
        };
        store
            .save_record_cas(&rec1, 0)
            .await
            .expect("initial insert with expected_version=0");

        // Duplicate insert with expected_version=0 must fail CAS.
        assert!(store.save_record_cas(&rec1, 0).await.is_err());

        // Stale version update must fail CAS.
        let mut rec2 = rec1.clone();
        rec2.completed_steps.push("reserve".into());
        rec2.version = 2;
        assert!(store.save_record_cas(&rec2, 99).await.is_err());

        // Correct expected_version=1 succeeds.
        store
            .save_record_cas(&rec2, 1)
            .await
            .expect("cas update with expected_version=1");

        // Persistence across store instances.
        let store2 = SqlSagaStore::sqlite(pool);
        let loaded = store2
            .load_record("saga-1")
            .await
            .expect("load_record")
            .expect("record should exist");
        assert_eq!(loaded.version, 2);
        assert_eq!(loaded.completed_steps, vec!["reserve".to_string()]);

        // Insert a terminal saga and verify list_incomplete returns only saga-1.
        let done = SagaRecord {
            saga_id: "saga-done".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Success,
            completed_steps: vec!["reserve".into()],
            compensated_steps: vec![],
            updated_at: 101,
            version: 1,
            tenant_id: None,
        };
        store2.save_record_cas(&done, 0).await.expect("insert done");
        let incomplete = store2.list_incomplete().await.expect("list_incomplete");
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].saga_id, "saga-1");
    }

    #[tokio::test]
    async fn sql_saga_store_fences_concurrent_execution_claims() {
        let (_pool, store) = sqlite_store().await;
        let rec = SagaRecord {
            saga_id: "saga-claim".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Pending,
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 200,
            version: 1,
            tenant_id: None,
        };
        store.save_record_cas(&rec, 0).await.expect("insert");

        let token = store
            .try_acquire_execution("saga-claim")
            .await
            .expect("first claim succeeds");
        assert!(
            store.try_acquire_execution("saga-claim").await.is_err(),
            "second claim must fail while first claim is held"
        );

        // Wrong token must not release the claim.
        store
            .release_execution("saga-claim", "wrong-token")
            .await
            .expect("wrong-token release is no-op");
        assert!(store.try_acquire_execution("saga-claim").await.is_err());

        // Matching token releases the claim, allowing re-acquisition.
        store
            .release_execution("saga-claim", &token)
            .await
            .expect("release with matching token");
        let token2 = store
            .try_acquire_execution("saga-claim")
            .await
            .expect("re-acquire after release");
        assert_ne!(token, token2);
    }

    #[tokio::test]
    async fn resume_from_handle_succeeds_on_version_zero_handle_with_sql_store() {
        use crate::saga::coordinator::workflow::{Saga, SagaRecoveryHandle, SagaRecoveryPhase};
        use std::sync::Arc;

        let (_pool, store) = sqlite_store().await;
        let saga = Saga::<Vec<&'static str>>::new("v0_sql_recovery")
            .with_store(Arc::new(store))
            .step(
                "step_1",
                |ctx| {
                    ctx.push("step_1");
                    async { Ok(()) }
                },
                |_| async { Ok(()) },
            )
            .step(
                "step_2",
                |ctx| {
                    ctx.push("step_2");
                    async { Ok(()) }
                },
                |_| async { Ok(()) },
            );

        let handle = SagaRecoveryHandle {
            saga_id: "saga-v0-recovery".into(),
            saga_name: "v0_sql_recovery".into(),
            context: vec!["initial"],
            phase: SagaRecoveryPhase::Forward,
            completed_steps: Vec::new(),
            compensated_steps: Vec::new(),
            version: 0,
        };

        let report = saga
            .resume_from_handle(handle)
            .await
            .expect("resume_from_handle on version == 0 must succeed under SqlSagaStore");
        assert!(report.status.is_success());
        assert_eq!(report.context, vec!["initial", "step_1", "step_2"]);
        assert_eq!(
            report.completed_steps,
            vec!["step_1".to_string(), "step_2".to_string()]
        );
    }

    #[tokio::test]
    async fn sql_saga_store_rejects_stale_claim_token_cas() {
        let (_pool, store) = sqlite_store().await;
        let rec1 = SagaRecord {
            saga_id: "saga-fence".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Pending,
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 300,
            version: 1,
            tenant_id: None,
        };
        store.save_record_cas(&rec1, 0).await.expect("insert");

        let token_a = store
            .try_acquire_execution("saga-fence")
            .await
            .expect("worker A acquires claim");
        assert!(
            store
                .renew_execution("saga-fence", &token_a)
                .await
                .expect("worker A renews active claim")
        );

        // Worker A releases and Worker B takes over the claim.
        store
            .release_execution("saga-fence", &token_a)
            .await
            .expect("worker A releases claim");
        let token_b = store
            .try_acquire_execution("saga-fence")
            .await
            .expect("worker B acquires claim");

        // Stale worker A attempts CAS with its old token -> MUST be rejected.
        let mut rec2 = rec1.clone();
        rec2.status = SagaStatus::Running {
            current_step: "step_1".into(),
        };
        rec2.version = 2;
        assert!(
            store
                .save_record_cas_with_claim(&rec2, 1, Some(&token_a))
                .await
                .is_err(),
            "stale claim_token CAS must be rejected when another worker holds the claim"
        );
        assert!(
            !store
                .renew_execution("saga-fence", &token_a)
                .await
                .expect("stale claim_token renewal should return Ok(false)"),
            "stale claim_token renewal must be rejected"
        );

        // Current claimant worker B succeeds with its token.
        store
            .save_record_cas_with_claim(&rec2, 1, Some(&token_b))
            .await
            .expect("active claimant CAS must succeed");

        let loaded = store
            .load_record("saga-fence")
            .await
            .expect("load")
            .expect("record exists");
        assert_eq!(loaded.version, 2);
    }

    #[tokio::test]
    async fn sql_saga_create_and_claim_fences_concurrent_claim_immediately() {
        let (_pool, store) = sqlite_store().await;
        let rec = SagaRecord {
            saga_id: "saga-atomic-claim".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Pending,
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 400,
            version: 1,
            tenant_id: None,
        };
        let token = store
            .create_and_claim_record(&rec)
            .await
            .expect("atomic create_and_claim_record succeeds");

        // Concurrent worker attempting to acquire the claim immediately must fail!
        assert!(
            store
                .try_acquire_execution("saga-atomic-claim")
                .await
                .is_err(),
            "concurrent try_acquire_execution must fail while initial create+claim token is held"
        );

        // Release and verify claim becomes acquirable.
        store
            .release_execution("saga-atomic-claim", &token)
            .await
            .expect("release");
        assert!(
            store
                .try_acquire_execution("saga-atomic-claim")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn resume_from_handle_reconciles_authoritative_record_after_contention() {
        use crate::saga::coordinator::workflow::{Saga, SagaRecoveryHandle, SagaRecoveryPhase};
        use std::sync::Arc;

        let (_pool, store) = sqlite_store().await;
        let store_arc = Arc::new(store.clone());

        // Persist a saga record at version 3 with step_1 completed and currently Compensating.
        let persisted = SagaRecord {
            saga_id: "saga-reconcile".into(),
            saga_name: "reconcile_flow".into(),
            status: SagaStatus::Pending,
            completed_steps: vec!["step_1".into()],
            compensated_steps: vec![],
            updated_at: 500,
            version: 1,
            tenant_id: None,
        };
        store.save_record_cas(&persisted, 0).await.unwrap();
        let mut persisted_v2 = persisted.clone();
        persisted_v2.status = SagaStatus::Compensating {
            current_step: "step_1".into(),
            error: Some(SagaError::ActionFailed {
                step: "step_2".into(),
                message: "boom".into(),
            }),
        };
        persisted_v2.version = 2;
        store.save_record_cas(&persisted_v2, 1).await.unwrap();

        // Hold claim while another caller tries to compensate_crashed_recoverable -> produces
        // a stale handle with version = 0, completed_steps = [].
        let saga = Saga::<Vec<&'static str>>::new("reconcile_flow")
            .with_store(store_arc)
            .step(
                "step_1",
                |ctx| {
                    ctx.push("exec_1");
                    async { Ok(()) }
                },
                |ctx| {
                    ctx.push("comp_1");
                    async { Ok(()) }
                },
            )
            .step(
                "step_2",
                |ctx| {
                    ctx.push("exec_2");
                    async { Ok(()) }
                },
                |ctx| {
                    ctx.push("comp_2");
                    async { Ok(()) }
                },
            );

        let stale_handle = SagaRecoveryHandle {
            saga_id: "saga-reconcile".into(),
            saga_name: "reconcile_flow".into(),
            context: vec!["ctx"],
            phase: SagaRecoveryPhase::Compensating {
                error: None,
                compensation_errors: vec![],
            },
            completed_steps: vec![],
            compensated_steps: vec![],
            version: 0,
        };

        // resume_from_handle MUST reconcile version=2 and completed_steps=["step_1"] from DB
        // instead of failing CAS with expected_version=0!
        let report = saga
            .resume_from_handle(stale_handle)
            .await
            .expect("resume_from_handle must reconcile authoritative SagaRecord");
        assert!(matches!(report.status, SagaStatus::Compensated { .. }));
        assert_eq!(report.context, vec!["ctx", "comp_1"]);
        assert_eq!(report.compensated_steps, vec!["step_1".to_string()]);
    }

    #[tokio::test]
    async fn resume_from_handle_reconciles_version_zero_forward_handle_against_persisted_saga() {
        use crate::saga::coordinator::workflow::{Saga, SagaRecoveryPhase};
        use std::sync::Arc;

        let (_pool, store) = sqlite_store().await;
        let store_arc = Arc::new(store.clone());

        // Persist a saga at version 2 with step_1 already completed and currently Running.
        let v1 = SagaRecord {
            saga_id: "saga-v0-forward".into(),
            saga_name: "forward_reconcile".into(),
            status: SagaStatus::Pending,
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 500,
            version: 1,
            tenant_id: None,
        };
        store.save_record_cas(&v1, 0).await.unwrap();
        let v2 = SagaRecord {
            status: SagaStatus::Running {
                current_step: "step_2".into(),
            },
            completed_steps: vec!["step_1".into()],
            version: 2,
            tenant_id: None,
            ..v1
        };
        store.save_record_cas(&v2, 1).await.unwrap();

        // Worker A holds the execution claim; Worker B calls `resume_recoverable`, which fails
        // claim acquisition and produces a stale `version == 0 && Forward` handle (`P2-05`).
        let worker_a_token = store
            .try_acquire_execution("saga-v0-forward")
            .await
            .expect("worker A acquires claim");

        let saga = Saga::<Vec<&'static str>>::new("forward_reconcile")
            .with_store(store_arc)
            .step(
                "step_1",
                |ctx| {
                    ctx.push("exec_1");
                    async { Ok(()) }
                },
                |_| async { Ok(()) },
            )
            .step(
                "step_2",
                |ctx| {
                    ctx.push("exec_2");
                    async { Ok(()) }
                },
                |_| async { Ok(()) },
            );

        let contended_err = match saga
            .resume_recoverable("saga-v0-forward", vec!["ctx"])
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("worker B must fail while worker A holds claim"),
        };
        assert_eq!(contended_err.handle.version, 0);
        assert!(matches!(
            contended_err.handle.phase,
            SagaRecoveryPhase::Forward
        ));

        // Worker A releases its claim; retrying via `resume_from_handle` MUST reconcile
        // the persisted version=2 record and finish step_2 cleanly (no infinite CAS loop).
        store
            .release_execution("saga-v0-forward", &worker_a_token)
            .await
            .unwrap();

        let report = saga
            .resume_from_handle(*contended_err.handle)
            .await
            .expect("resume_from_handle must reconcile version == 0 Forward handle");
        assert!(matches!(report.status, SagaStatus::Success));
        assert_eq!(report.context, vec!["ctx", "exec_2"]);
        assert_eq!(
            report.completed_steps,
            vec!["step_1".to_string(), "step_2".to_string()]
        );
    }

    #[tokio::test]
    async fn sql_saga_store_rejects_renew_and_cas_after_claim_ttl_expiry() {
        let pool = rume_data::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("connect sqlite::memory:");
        let store = SqlSagaStore::sqlite_migrated(pool.clone())
            .await
            .expect("init_schema");

        let rec1 = SagaRecord {
            saga_id: "saga-expire".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Pending,
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 400,
            version: 1,
            tenant_id: None,
        };
        store.save_record_cas(&rec1, 0).await.expect("insert");

        let token = store
            .try_acquire_execution("saga-expire")
            .await
            .expect("acquire claim");

        // Why backdate: renew/CAS compare against the database clock, so
        // expiring the persisted claim is exact and needs no wall-clock sleep.
        sqlx::query("UPDATE rume_sagas SET claim_expires_at = 0 WHERE saga_id = ?")
            .bind("saga-expire")
            .execute(&pool)
            .await
            .expect("expire claim");

        let renew_res = store
            .renew_execution("saga-expire", &token)
            .await
            .expect("expired renewal should return Ok(false)");
        assert!(
            !renew_res,
            "expired worker must not be able to renew its own claim"
        );

        let mut rec2 = rec1.clone();
        rec2.status = SagaStatus::Running {
            current_step: "step_1".into(),
        };
        rec2.version = 2;
        assert!(
            store
                .save_record_cas_with_claim(&rec2, 1, Some(&token))
                .await
                .is_err(),
            "expired worker must not be able to commit a CAS update even when no second worker overwrote claim_token"
        );
    }

    #[tokio::test]
    async fn sql_saga_store_round_trips_tenant_and_fences_claimless_saves() {
        let (_pool, store) = sqlite_store().await;
        let rec = SagaRecord {
            saga_id: "s-tenant".into(),
            saga_name: "order_flow".into(),
            status: SagaStatus::Pending,
            completed_steps: vec![],
            compensated_steps: vec![],
            updated_at: 100,
            version: 1,
            tenant_id: Some("acme".into()),
        };
        let token = store
            .create_and_claim_record(&rec)
            .await
            .expect("create and claim");

        let loaded = store
            .load_record_scoped(Some("acme"), "s-tenant")
            .await
            .unwrap()
            .expect("tenant sees its record");
        assert_eq!(loaded.tenant_id.as_deref(), Some("acme"));
        assert!(
            store
                .load_record_scoped(Some("globex"), "s-tenant")
                .await
                .unwrap()
                .is_none(),
            "another tenant must not load the record"
        );

        let mut update = rec.clone();
        update.version = 2;
        update.status = SagaStatus::Running {
            current_step: "reserve".into(),
        };
        assert!(
            store.save_record_cas(&update, 1).await.is_err(),
            "claim-less save must not overwrite an active claim"
        );
        store
            .save_record_cas_with_claim(&update, 1, Some(&token))
            .await
            .expect("fenced save");
        store
            .release_execution("s-tenant", &token)
            .await
            .expect("release claim");

        let mut after = update.clone();
        after.version = 3;
        store
            .save_record_cas(&after, 2)
            .await
            .expect("claim-less save after release");

        assert_eq!(
            store
                .list_incomplete_scoped(Some("acme"))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .list_incomplete_scoped(Some("globex"))
                .await
                .unwrap()
                .is_empty()
        );
    }
}
