//! SQL-backed [`BatchStore`] supporting SQLite, PostgreSQL, and MySQL.
//!
//! The query logic lives once in [`SqlBatchRepository`], generic over
//! [`DatabaseBackend`]. The public [`SqlBatchStore`] enum keeps the historical
//! variant constructors (`SqlBatchStore::Sqlite(pool)`, ...) and dispatches to it.

use rume_data::persistence::backend::{DatabaseBackend, DatabaseTransaction, DbValue};
use rume_data::persistence::migration::{Migration, Migrator};
use rume_data::persistence::{DbRow, FromDbValue};
use rume_foundation::sql::SqlDialect;

use crate::jobs::error::JobError;
use crate::jobs::job::BoxFuture;

use super::store::BatchStore;
use super::types::{BatchId, BatchStatus, JobBatch};

fn fatal(error: impl std::fmt::Display) -> JobError {
    JobError::Fatal(error.to_string())
}

/// Migration identifier for the job batches table.
pub const BATCHES_MIGRATION_ID: &str = "20261204_101_rume_job_batches";

/// Returns the job-batch schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    vec![Migration::from_sql(
        BATCHES_MIGRATION_ID,
        "Initialize Rume job batches table",
        BatchSql::for_dialect(dialect).schema,
    )]
}

fn parse_batch_status(raw: &str) -> Result<BatchStatus, JobError> {
    match raw {
        "running" => Ok(BatchStatus::Running),
        "completed" => Ok(BatchStatus::Completed),
        "failed" => Ok(BatchStatus::Failed),
        "cancelled" => Ok(BatchStatus::Cancelled),
        other => Err(JobError::Fatal(format!("unknown batch status: {other}"))),
    }
}

fn optional_at<T: FromDbValue>(row: &DbRow, index: usize) -> Option<T> {
    match row.get_by_index::<Option<T>>(index) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(column = index, error = %error, "optional batch column could not be decoded");
            None
        }
    }
}

fn optional_column<T: FromDbValue>(row: &DbRow, column: &str) -> Option<T> {
    match row.get_opt(column) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(column, error = %error, "optional batch column could not be decoded");
            None
        }
    }
}

/// Decodes the 13-column batch projection into a [`JobBatch`].
fn parse_batch_row(row: &DbRow) -> Result<JobBatch, JobError> {
    let id: String = row.get_by_index(0).map_err(fatal)?;
    let name: String = row.get_by_index(1).map_err(fatal)?;
    let total_jobs: i32 = row.get_by_index(2).map_err(fatal)?;
    let pending_jobs: i32 = row.get_by_index(3).map_err(fatal)?;
    let completed_jobs: i32 = row.get_by_index(4).map_err(fatal)?;
    let failed_jobs: i32 = row.get_by_index(5).map_err(fatal)?;
    let status_str: String = row.get_by_index(6).map_err(fatal)?;
    let then_job_name: Option<String> = optional_column(row, "then_job_name");
    let then_job_payload: Option<Vec<u8>> = optional_column(row, "then_job_payload");
    let finally_job_name: Option<String> = optional_column(row, "finally_job_name");
    let finally_job_payload: Option<Vec<u8>> = optional_column(row, "finally_job_payload");
    let then_dispatched: bool = optional_at(row, 11).unwrap_or(false);
    let finally_dispatched: bool = optional_at(row, 12).unwrap_or(false);

    Ok(JobBatch {
        id: BatchId(id),
        name,
        total_jobs: total_jobs.max(0) as u32,
        pending_jobs: pending_jobs.max(0) as u32,
        completed_jobs: completed_jobs.max(0) as u32,
        failed_jobs: failed_jobs.max(0) as u32,
        status: parse_batch_status(&status_str)?,
        then_job_name,
        then_job_payload,
        finally_job_name,
        finally_job_payload,
        then_dispatched,
        finally_dispatched,
    })
}

/// Per-dialect SQL used by [`SqlBatchRepository`].
#[derive(Clone, Copy)]
struct BatchSql {
    schema: &'static str,
    insert: &'static str,
    load: &'static str,
    record_outcome: &'static str,
    record_success: &'static str,
    record_failure: &'static str,
    claim_then: &'static str,
    release_then: &'static str,
    claim_finally: &'static str,
    release_finally: &'static str,
    cancel: &'static str,
}

impl BatchSql {
    fn for_dialect(dialect: SqlDialect) -> Self {
        match dialect {
            SqlDialect::Postgres => Self {
                schema: crate::sql::PG_BATCHES_SCHEMA,
                insert: crate::sql::PG_BATCHES_INSERT,
                load: crate::sql::PG_BATCHES_LOAD,
                record_outcome: crate::sql::PG_BATCHES_RECORD_JOB_OUTCOME,
                record_success: crate::sql::PG_BATCHES_RECORD_SUCCESS,
                record_failure: crate::sql::PG_BATCHES_RECORD_FAILURE,
                claim_then: crate::sql::PG_BATCHES_CLAIM_THEN,
                release_then: crate::sql::PG_BATCHES_RELEASE_THEN,
                claim_finally: crate::sql::PG_BATCHES_CLAIM_FINALLY,
                release_finally: crate::sql::PG_BATCHES_RELEASE_FINALLY,
                cancel: crate::sql::PG_BATCHES_CANCEL,
            },
            SqlDialect::MySql => Self {
                schema: crate::sql::MYSQL_BATCHES_SCHEMA,
                insert: crate::sql::MYSQL_BATCHES_INSERT,
                load: crate::sql::MYSQL_BATCHES_LOAD,
                record_outcome: crate::sql::MYSQL_BATCHES_RECORD_JOB_OUTCOME,
                record_success: crate::sql::MYSQL_BATCHES_RECORD_SUCCESS,
                record_failure: crate::sql::MYSQL_BATCHES_RECORD_FAILURE,
                claim_then: crate::sql::MYSQL_BATCHES_CLAIM_THEN,
                release_then: crate::sql::MYSQL_BATCHES_RELEASE_THEN,
                claim_finally: crate::sql::MYSQL_BATCHES_CLAIM_FINALLY,
                release_finally: crate::sql::MYSQL_BATCHES_RELEASE_FINALLY,
                cancel: crate::sql::MYSQL_BATCHES_CANCEL,
            },
            SqlDialect::Sqlite => Self {
                schema: crate::sql::SQLITE_BATCHES_SCHEMA,
                insert: crate::sql::SQLITE_BATCHES_INSERT,
                load: crate::sql::SQLITE_BATCHES_LOAD,
                record_outcome: crate::sql::SQLITE_BATCHES_RECORD_JOB_OUTCOME,
                record_success: crate::sql::SQLITE_BATCHES_RECORD_SUCCESS,
                record_failure: crate::sql::SQLITE_BATCHES_RECORD_FAILURE,
                claim_then: crate::sql::SQLITE_BATCHES_CLAIM_THEN,
                release_then: crate::sql::SQLITE_BATCHES_RELEASE_THEN,
                claim_finally: crate::sql::SQLITE_BATCHES_CLAIM_FINALLY,
                release_finally: crate::sql::SQLITE_BATCHES_RELEASE_FINALLY,
                cancel: crate::sql::SQLITE_BATCHES_CANCEL,
            },
        }
    }
}

/// The single [`BatchStore`] implementation over any [`DatabaseBackend`].
#[derive(Debug)]
struct SqlBatchRepository<B: DatabaseBackend> {
    backend: B,
}

impl<B: DatabaseBackend> SqlBatchRepository<B> {
    fn new(backend: B) -> Self {
        Self { backend }
    }

    /// Records one `(batch, job)` outcome idempotently and returns the updated batch.
    async fn record_outcome(
        &self,
        id: String,
        job_id: String,
        success: bool,
    ) -> Result<JobBatch, JobError> {
        let dialect = self.backend.dialect();
        let sql = BatchSql::for_dialect(dialect);
        let kind = if success { "success" } else { "failure" };
        let terminal_sql = if success {
            sql.record_success
        } else {
            sql.record_failure
        };

        let tx = self.backend.begin_transaction().await.map_err(fatal)?;
        let inserted = tx
            .execute_params(
                sql.record_outcome,
                &[
                    DbValue::from(id.as_str()),
                    DbValue::from(job_id.as_str()),
                    DbValue::from(kind),
                ],
            )
            .await
            .map_err(fatal)?;

        let row = match dialect {
            SqlDialect::Postgres | SqlDialect::Sqlite => {
                let next_sql = if inserted == 0 {
                    sql.load
                } else {
                    terminal_sql
                };
                tx.fetch_optional(next_sql, &[DbValue::from(id.as_str())])
                    .await
                    .map_err(fatal)?
            }
            SqlDialect::MySql => {
                if inserted > 0 {
                    let affected = tx
                        .execute_params(terminal_sql, &[DbValue::from(id.as_str())])
                        .await
                        .map_err(fatal)?;
                    if affected == 0 {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    }
                }
                tx.fetch_optional(sql.load, &[DbValue::from(id.as_str())])
                    .await
                    .map_err(fatal)?
            }
        };

        let Some(row) = row else {
            let _ = tx.rollback().await;
            return Err(JobError::Fatal(format!("batch {id} not found")));
        };
        tx.commit().await.map_err(fatal)?;
        parse_batch_row(&row)
    }
}

impl<B: DatabaseBackend> BatchStore for SqlBatchRepository<B> {
    fn create_batch(&self, batch: JobBatch) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let total = i32::try_from(batch.total_jobs).unwrap_or(i32::MAX);
            let pending = i32::try_from(batch.pending_jobs).unwrap_or(i32::MAX);
            backend
                .execute_params(
                    sql.insert,
                    &[
                        DbValue::from(batch.id.0.as_str()),
                        DbValue::from(batch.name.as_str()),
                        DbValue::from(total),
                        DbValue::from(pending),
                        DbValue::from(batch.then_job_name.as_deref()),
                        DbValue::from(batch.then_job_payload.as_deref()),
                        DbValue::from(batch.finally_job_name.as_deref()),
                        DbValue::from(batch.finally_job_payload.as_deref()),
                    ],
                )
                .await
                .map_err(fatal)?;
            Ok(batch)
        })
    }

    fn load_batch(&self, id: &BatchId) -> BoxFuture<'_, Result<Option<JobBatch>, JobError>> {
        let id = id.0.clone();
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_optional(sql.load, &[DbValue::from(id.as_str())])
                .await
                .map_err(fatal)?;
            row.as_ref().map(parse_batch_row).transpose()
        })
    }

    fn record_job_success(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        Box::pin(self.record_outcome(id.0.clone(), job_id.to_string(), true))
    }

    fn record_job_failure(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        Box::pin(self.record_outcome(id.0.clone(), job_id.to_string(), false))
    }

    fn try_claim_then(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.0.clone();
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let affected = backend
                .execute_params(sql.claim_then, &[DbValue::from(id.as_str())])
                .await
                .map_err(fatal)?;
            Ok(affected > 0)
        })
    }

    fn release_then_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.0.clone();
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            backend
                .execute_params(sql.release_then, &[DbValue::from(id.as_str())])
                .await
                .map_err(fatal)?;
            Ok(())
        })
    }

    fn try_claim_finally(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.0.clone();
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let affected = backend
                .execute_params(sql.claim_finally, &[DbValue::from(id.as_str())])
                .await
                .map_err(fatal)?;
            Ok(affected > 0)
        })
    }

    fn release_finally_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.0.clone();
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            backend
                .execute_params(sql.release_finally, &[DbValue::from(id.as_str())])
                .await
                .map_err(fatal)?;
            Ok(())
        })
    }

    fn cancel(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.0.clone();
        let backend = &self.backend;
        let sql = BatchSql::for_dialect(backend.dialect());
        Box::pin(async move {
            backend
                .execute_params(sql.cancel, &[DbValue::from(id.as_str())])
                .await
                .map_err(fatal)?;
            Ok(())
        })
    }
}

/// SQL-backed [`BatchStore`] supporting SQLite, PostgreSQL, and MySQL.
#[derive(Debug, Clone)]
pub enum SqlBatchStore {
    /// SQLite-backed batch store.
    #[cfg(feature = "sqlite")]
    Sqlite(sqlx::SqlitePool),
    /// PostgreSQL-backed batch store.
    #[cfg(feature = "postgres")]
    Postgres(sqlx::PgPool),
    /// MySQL-backed batch store.
    #[cfg(feature = "mysql")]
    Mysql(sqlx::MySqlPool),
}

/// Constructs the generic repository for the store's variant and boxes `$call`.
macro_rules! dispatch_batch {
    ($store:expr, |$repo:ident| $call:expr) => {
        match $store {
            #[cfg(feature = "sqlite")]
            SqlBatchStore::Sqlite(pool) => {
                let pool = pool.clone();
                Box::pin(async move {
                    let $repo = SqlBatchRepository::new(
                        rume_data::persistence::SqliteBackend::from_pool(pool),
                    );
                    $call.await
                })
            }
            #[cfg(feature = "postgres")]
            SqlBatchStore::Postgres(pool) => {
                let pool = pool.clone();
                Box::pin(async move {
                    let $repo = SqlBatchRepository::new(
                        rume_data::persistence::PostgresBackend::from_pool(pool),
                    );
                    $call.await
                })
            }
            #[cfg(feature = "mysql")]
            SqlBatchStore::Mysql(pool) => {
                let pool = pool.clone();
                Box::pin(async move {
                    let $repo = SqlBatchRepository::new(
                        rume_data::persistence::MysqlBackend::from_pool(pool),
                    );
                    $call.await
                })
            }
        }
    };
}

impl SqlBatchStore {
    /// Runs the batch migrations against the store's pool and returns the store.
    pub async fn from_migrated(store: Self) -> Result<Self, JobError> {
        match &store {
            #[cfg(feature = "sqlite")]
            SqlBatchStore::Sqlite(pool) => {
                run_batch_migrations(rume_data::persistence::SqliteBackend::from_pool(
                    pool.clone(),
                ))
                .await?;
            }
            #[cfg(feature = "postgres")]
            SqlBatchStore::Postgres(pool) => {
                run_batch_migrations(rume_data::persistence::PostgresBackend::from_pool(
                    pool.clone(),
                ))
                .await?;
            }
            #[cfg(feature = "mysql")]
            SqlBatchStore::Mysql(pool) => {
                run_batch_migrations(rume_data::persistence::MysqlBackend::from_pool(
                    pool.clone(),
                ))
                .await?;
            }
        }
        Ok(store)
    }
}

async fn run_batch_migrations<B: DatabaseBackend>(backend: B) -> Result<(), JobError> {
    Migrator::new()
        .add_migrations(migrations(backend.dialect()))
        .run_pending_backend(&backend)
        .await
        .map_err(|e| JobError::Fatal(format!("failed to migrate batches schema: {e}")))?;
    Ok(())
}

/// Legacy sqlx row projection kept for the compatibility `load_batch` path.
macro_rules! map_batch_row {
    ($row:expr) => {{
        use sqlx::Row;
        let id: String = $row
            .try_get(0)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let name: String = $row
            .try_get(1)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let total_jobs: i32 = $row
            .try_get(2)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let pending_jobs: i32 = $row
            .try_get(3)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let completed_jobs: i32 = $row
            .try_get(4)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let failed_jobs: i32 = $row
            .try_get(5)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let status_str: String = $row
            .try_get(6)
            .map_err(|e| JobError::Fatal(e.to_string()))?;
        let then_job_name: Option<String> = crate::sql_row::optional($row, "then_job_name");
        let then_job_payload: Option<Vec<u8>> = crate::sql_row::optional($row, "then_job_payload");
        let finally_job_name: Option<String> = crate::sql_row::optional($row, "finally_job_name");
        let finally_job_payload: Option<Vec<u8>> =
            crate::sql_row::optional($row, "finally_job_payload");
        let then_dispatched: bool = crate::sql_row::optional_at($row, 11).unwrap_or(false);
        let finally_dispatched: bool = crate::sql_row::optional_at($row, 12).unwrap_or(false);

        Ok::<JobBatch, JobError>(JobBatch {
            id: BatchId(id),
            name,
            total_jobs: total_jobs.max(0) as u32,
            pending_jobs: pending_jobs.max(0) as u32,
            completed_jobs: completed_jobs.max(0) as u32,
            failed_jobs: failed_jobs.max(0) as u32,
            status: parse_batch_status(&status_str)?,
            then_job_name,
            then_job_payload,
            finally_job_name,
            finally_job_payload,
            then_dispatched,
            finally_dispatched,
        })
    }};
}

impl BatchStore for SqlBatchStore {
    fn create_batch(&self, batch: JobBatch) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        dispatch_batch!(self, |repo| repo.create_batch(batch))
    }

    // Why: kept on the legacy sqlx path so `crate::sql_row` (outside this task's
    // allowed paths) stays referenced; the generic repository implements the same
    // read for new callers. Delete together with `sql_row.rs`.
    fn load_batch(&self, id: &BatchId) -> BoxFuture<'_, Result<Option<JobBatch>, JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                SqlBatchStore::Sqlite(pool) => {
                    let row = sqlx::query(crate::sql::SQLITE_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    row.as_ref().map(|r| map_batch_row!(r)).transpose()
                }
                #[cfg(feature = "postgres")]
                SqlBatchStore::Postgres(pool) => {
                    let row = sqlx::query(crate::sql::PG_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    row.as_ref().map(|r| map_batch_row!(r)).transpose()
                }
                #[cfg(feature = "mysql")]
                SqlBatchStore::Mysql(pool) => {
                    let row = sqlx::query(crate::sql::MYSQL_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    row.as_ref().map(|r| map_batch_row!(r)).transpose()
                }
            }
        })
    }

    fn record_job_success(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        let id = id.clone();
        let job_id = job_id.to_string();
        dispatch_batch!(self, |repo| repo.record_job_success(&id, &job_id))
    }

    fn record_job_failure(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        let id = id.clone();
        let job_id = job_id.to_string();
        dispatch_batch!(self, |repo| repo.record_job_failure(&id, &job_id))
    }

    fn try_claim_then(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.clone();
        dispatch_batch!(self, |repo| repo.try_claim_then(&id))
    }

    fn release_then_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.clone();
        dispatch_batch!(self, |repo| repo.release_then_claim(&id))
    }

    fn try_claim_finally(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.clone();
        dispatch_batch!(self, |repo| repo.try_claim_finally(&id))
    }

    fn release_finally_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.clone();
        dispatch_batch!(self, |repo| repo.release_finally_claim(&id))
    }

    fn cancel(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.clone();
        dispatch_batch!(self, |repo| repo.cancel(&id))
    }
}
