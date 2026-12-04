use crate::jobs::error::JobError;
use crate::jobs::job::BoxFuture;

use super::store::BatchStore;
use super::types::{BatchId, BatchStatus, JobBatch};

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
fn parse_batch_status(raw: &str) -> Result<BatchStatus, JobError> {
    match raw {
        "running" => Ok(BatchStatus::Running),
        "completed" => Ok(BatchStatus::Completed),
        "failed" => Ok(BatchStatus::Failed),
        "cancelled" => Ok(BatchStatus::Cancelled),
        other => Err(JobError::Fatal(format!("unknown batch status: {other}"))),
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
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
        // Why: look these up by name so `sql_row::optional` stays the shared
        // optional-decoding choke point (every SELECT/RETURNING projects these columns).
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

/// SQL-backed [`BatchStore`] supporting SQLite, PostgreSQL, and MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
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

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl SqlBatchStore {
    /// Initializes the `rume_job_batches` table for the configured SQL dialect.
    pub async fn init_schema(&self) -> Result<(), JobError> {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(pool) => {
                sqlx::raw_sql(rume_data::sql::SQLITE_BATCHES_SCHEMA)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(format!("failed to init sqlite batches: {e}")))?;
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(pool) => {
                sqlx::raw_sql(rume_data::sql::PG_BATCHES_SCHEMA)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(format!("failed to init pg batches: {e}")))?;
            }
            #[cfg(feature = "mysql")]
            Self::Mysql(pool) => {
                sqlx::raw_sql(rume_data::sql::MYSQL_BATCHES_SCHEMA)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(format!("failed to init mysql batches: {e}")))?;
            }
        }
        Ok(())
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
impl BatchStore for SqlBatchStore {
    fn create_batch(&self, batch: JobBatch) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        Box::pin(async move {
            let total = i32::try_from(batch.total_jobs).unwrap_or(i32::MAX);
            let pending = i32::try_from(batch.pending_jobs).unwrap_or(i32::MAX);
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    sqlx::query(rume_data::sql::SQLITE_BATCHES_INSERT)
                        .bind(&batch.id.0)
                        .bind(&batch.name)
                        .bind(total)
                        .bind(pending)
                        .bind(&batch.then_job_name)
                        .bind(&batch.then_job_payload)
                        .bind(&batch.finally_job_name)
                        .bind(&batch.finally_job_payload)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    sqlx::query(rume_data::sql::PG_BATCHES_INSERT)
                        .bind(&batch.id.0)
                        .bind(&batch.name)
                        .bind(total)
                        .bind(pending)
                        .bind(&batch.then_job_name)
                        .bind(&batch.then_job_payload)
                        .bind(&batch.finally_job_name)
                        .bind(&batch.finally_job_payload)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    sqlx::query(rume_data::sql::MYSQL_BATCHES_INSERT)
                        .bind(&batch.id.0)
                        .bind(&batch.name)
                        .bind(total)
                        .bind(pending)
                        .bind(&batch.then_job_name)
                        .bind(&batch.then_job_payload)
                        .bind(&batch.finally_job_name)
                        .bind(&batch.finally_job_payload)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
            }
            Ok(batch)
        })
    }

    fn load_batch(&self, id: &BatchId) -> BoxFuture<'_, Result<Option<JobBatch>, JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    let row = sqlx::query(rume_data::sql::SQLITE_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    row.as_ref().map(|r| map_batch_row!(r)).transpose()
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    let row = sqlx::query(rume_data::sql::PG_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    row.as_ref().map(|r| map_batch_row!(r)).transpose()
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    let row = sqlx::query(rume_data::sql::MYSQL_BATCHES_LOAD)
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
        let id = id.0.clone();
        let job_id = job_id.to_string();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    let mut tx = pool
                        .begin()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    let inserted = sqlx::query(rume_data::sql::SQLITE_BATCHES_RECORD_JOB_OUTCOME)
                        .bind(&id)
                        .bind(&job_id)
                        .bind("success")
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                        .rows_affected();
                    let row = if inserted == 0 {
                        sqlx::query(rume_data::sql::SQLITE_BATCHES_LOAD)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    } else {
                        sqlx::query(rume_data::sql::SQLITE_BATCHES_RECORD_SUCCESS)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    };
                    let Some(row) = row else {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    };
                    tx.commit()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    map_batch_row!(&row)
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    let mut tx = pool
                        .begin()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    let inserted = sqlx::query(rume_data::sql::PG_BATCHES_RECORD_JOB_OUTCOME)
                        .bind(&id)
                        .bind(&job_id)
                        .bind("success")
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                        .rows_affected();
                    let row = if inserted == 0 {
                        sqlx::query(rume_data::sql::PG_BATCHES_LOAD)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    } else {
                        sqlx::query(rume_data::sql::PG_BATCHES_RECORD_SUCCESS)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    };
                    let Some(row) = row else {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    };
                    tx.commit()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    map_batch_row!(&row)
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    let mut tx = pool
                        .begin()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    let inserted = sqlx::query(rume_data::sql::MYSQL_BATCHES_RECORD_JOB_OUTCOME)
                        .bind(&id)
                        .bind(&job_id)
                        .bind("success")
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                        .rows_affected();
                    if inserted > 0 {
                        let res = sqlx::query(rume_data::sql::MYSQL_BATCHES_RECORD_SUCCESS)
                            .bind(&id)
                            .execute(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?;
                        if res.rows_affected() == 0 {
                            let _ = tx.rollback().await;
                            return Err(JobError::Fatal(format!("batch {id} not found")));
                        }
                    }
                    let Some(row) = sqlx::query(rume_data::sql::MYSQL_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                    else {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    };
                    tx.commit()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    map_batch_row!(&row)
                }
            }
        })
    }

    fn record_job_failure(
        &self,
        id: &BatchId,
        job_id: &str,
    ) -> BoxFuture<'_, Result<JobBatch, JobError>> {
        let id = id.0.clone();
        let job_id = job_id.to_string();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    let mut tx = pool
                        .begin()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    let inserted = sqlx::query(rume_data::sql::SQLITE_BATCHES_RECORD_JOB_OUTCOME)
                        .bind(&id)
                        .bind(&job_id)
                        .bind("failure")
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                        .rows_affected();
                    let row = if inserted == 0 {
                        sqlx::query(rume_data::sql::SQLITE_BATCHES_LOAD)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    } else {
                        sqlx::query(rume_data::sql::SQLITE_BATCHES_RECORD_FAILURE)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    };
                    let Some(row) = row else {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    };
                    tx.commit()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    map_batch_row!(&row)
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    let mut tx = pool
                        .begin()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    let inserted = sqlx::query(rume_data::sql::PG_BATCHES_RECORD_JOB_OUTCOME)
                        .bind(&id)
                        .bind(&job_id)
                        .bind("failure")
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                        .rows_affected();
                    let row = if inserted == 0 {
                        sqlx::query(rume_data::sql::PG_BATCHES_LOAD)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    } else {
                        sqlx::query(rume_data::sql::PG_BATCHES_RECORD_FAILURE)
                            .bind(&id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?
                    };
                    let Some(row) = row else {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    };
                    tx.commit()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    map_batch_row!(&row)
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    let mut tx = pool
                        .begin()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    let inserted = sqlx::query(rume_data::sql::MYSQL_BATCHES_RECORD_JOB_OUTCOME)
                        .bind(&id)
                        .bind(&job_id)
                        .bind("failure")
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                        .rows_affected();
                    if inserted > 0 {
                        let res = sqlx::query(rume_data::sql::MYSQL_BATCHES_RECORD_FAILURE)
                            .bind(&id)
                            .execute(&mut *tx)
                            .await
                            .map_err(|e| JobError::Fatal(e.to_string()))?;
                        if res.rows_affected() == 0 {
                            let _ = tx.rollback().await;
                            return Err(JobError::Fatal(format!("batch {id} not found")));
                        }
                    }
                    let Some(row) = sqlx::query(rume_data::sql::MYSQL_BATCHES_LOAD)
                        .bind(&id)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?
                    else {
                        let _ = tx.rollback().await;
                        return Err(JobError::Fatal(format!("batch {id} not found")));
                    };
                    tx.commit()
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                    map_batch_row!(&row)
                }
            }
        })
    }

    fn try_claim_then(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            let affected = match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => sqlx::query(rume_data::sql::SQLITE_BATCHES_CLAIM_THEN)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))?
                    .rows_affected(),
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => sqlx::query(rume_data::sql::PG_BATCHES_CLAIM_THEN)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))?
                    .rows_affected(),
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => sqlx::query(rume_data::sql::MYSQL_BATCHES_CLAIM_THEN)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))?
                    .rows_affected(),
            };
            Ok(affected > 0)
        })
    }

    fn release_then_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    sqlx::query(rume_data::sql::SQLITE_BATCHES_RELEASE_THEN)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    sqlx::query(rume_data::sql::PG_BATCHES_RELEASE_THEN)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    sqlx::query(rume_data::sql::MYSQL_BATCHES_RELEASE_THEN)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
            }
            Ok(())
        })
    }

    fn try_claim_finally(&self, id: &BatchId) -> BoxFuture<'_, Result<bool, JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            let affected = match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => sqlx::query(rume_data::sql::SQLITE_BATCHES_CLAIM_FINALLY)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))?
                    .rows_affected(),
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => sqlx::query(rume_data::sql::PG_BATCHES_CLAIM_FINALLY)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))?
                    .rows_affected(),
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => sqlx::query(rume_data::sql::MYSQL_BATCHES_CLAIM_FINALLY)
                    .bind(&id)
                    .execute(pool)
                    .await
                    .map_err(|e| JobError::Fatal(e.to_string()))?
                    .rows_affected(),
            };
            Ok(affected > 0)
        })
    }

    fn release_finally_claim(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    sqlx::query(rume_data::sql::SQLITE_BATCHES_RELEASE_FINALLY)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    sqlx::query(rume_data::sql::PG_BATCHES_RELEASE_FINALLY)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    sqlx::query(rume_data::sql::MYSQL_BATCHES_RELEASE_FINALLY)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
            }
            Ok(())
        })
    }

    fn cancel(&self, id: &BatchId) -> BoxFuture<'_, Result<(), JobError>> {
        let id = id.0.clone();
        Box::pin(async move {
            match self {
                #[cfg(feature = "sqlite")]
                Self::Sqlite(pool) => {
                    sqlx::query(rume_data::sql::SQLITE_BATCHES_CANCEL)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "postgres")]
                Self::Postgres(pool) => {
                    sqlx::query(rume_data::sql::PG_BATCHES_CANCEL)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
                #[cfg(feature = "mysql")]
                Self::Mysql(pool) => {
                    sqlx::query(rume_data::sql::MYSQL_BATCHES_CANCEL)
                        .bind(&id)
                        .execute(pool)
                        .await
                        .map_err(|e| JobError::Fatal(e.to_string()))?;
                }
            }
            Ok(())
        })
    }
}
