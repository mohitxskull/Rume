//! The single [`JobQueue`] implementation over any [`DatabaseBackend`].

use std::time::Duration;

use rume_data::persistence::backend::{DatabaseBackend, DatabaseTransaction, DbValue};
use rume_foundation::sql::SqlDialect;

use crate::jobs::error::JobError;
use crate::jobs::job::{BoxFuture, Job, QueuedJob, RawJob};
use crate::jobs::queue::JobQueue;

use super::SqlJobQueue;
use super::dialect::{JobSql, render_in_list};
use super::row::{RowOverrides, parse_queued_row};

fn fatal(error: impl std::fmt::Display) -> JobError {
    JobError::Fatal(error.to_string())
}

// Why: one bind list per dialect, kept 1:1 with each INSERT asset's placeholder
// order; grouping the scalars into a struct would obscure that mapping.
#[allow(clippy::too_many_arguments)]
fn insert_params(
    dialect: SqlDialect,
    id: &str,
    job: &RawJob,
    delay_ms: i64,
    max_attempts: i32,
    initial_backoff_ms: i64,
    max_backoff_ms: i64,
    timeout_ms: Option<i64>,
) -> Vec<DbValue> {
    let backoff_factor = job.retry_policy.backoff_factor;
    // Why: each dialect's INSERT asset has its own placeholder order; keep the
    // exact bind order the former per-dialect modules used.
    match dialect {
        SqlDialect::Postgres | SqlDialect::Sqlite => vec![
            DbValue::from(id),
            DbValue::from(job.name.as_str()),
            DbValue::from(job.payload.as_slice()),
            DbValue::from(max_attempts),
            DbValue::from(initial_backoff_ms),
            DbValue::from(max_backoff_ms),
            DbValue::from(backoff_factor),
            DbValue::from(timeout_ms),
            DbValue::from(job.idempotency_key.as_deref()),
            DbValue::from(job.tenant_id.as_deref()),
            DbValue::from(delay_ms),
            DbValue::from(job.trace_context.as_deref()),
            DbValue::from(job.queue.as_str()),
            DbValue::from(job.priority),
        ],
        SqlDialect::MySql => vec![
            DbValue::from(id),
            DbValue::from(job.name.as_str()),
            DbValue::from(job.queue.as_str()),
            DbValue::from(job.priority),
            DbValue::from(job.payload.as_slice()),
            DbValue::from(max_attempts),
            DbValue::from(initial_backoff_ms),
            DbValue::from(max_backoff_ms),
            DbValue::from(backoff_factor),
            DbValue::from(timeout_ms),
            DbValue::from(job.idempotency_key.as_deref()),
            DbValue::from(job.tenant_id.as_deref()),
            DbValue::from(delay_ms),
            DbValue::from(job.trace_context.as_deref()),
        ],
    }
}

/// Inserts a pre-serialized job inside an existing transaction.
pub(crate) async fn enqueue_raw_in_tx<T: DatabaseTransaction + ?Sized>(
    tx: &T,
    raw: &RawJob,
) -> Result<String, JobError> {
    let id = rume_foundation::id::uuid_v4().to_string();
    let dialect = tx.dialect();
    let sql = JobSql::for_dialect(dialect);
    let max_attempts = i32::try_from(raw.retry_policy.max_attempts).unwrap_or(i32::MAX);
    let initial_backoff_ms = i64::try_from(raw.retry_policy.initial_backoff_ms).unwrap_or(i64::MAX);
    let max_backoff_ms = i64::try_from(raw.retry_policy.max_backoff_ms).unwrap_or(i64::MAX);
    let timeout_ms = raw
        .timeout
        .map(|t| i64::try_from(t.as_millis()).unwrap_or(i64::MAX));
    let params = insert_params(
        dialect,
        &id,
        raw,
        0,
        max_attempts,
        initial_backoff_ms,
        max_backoff_ms,
        timeout_ms,
    );

    match dialect {
        SqlDialect::Postgres | SqlDialect::Sqlite => {
            let row = tx
                .fetch_optional(sql.insert, &params)
                .await
                .map_err(fatal)?;
            match row {
                Some(row) => Ok(row.get_by_index::<String>(0).unwrap_or(id)),
                None => Err(fatal("job insert returned no row")),
            }
        }
        SqlDialect::MySql => {
            // Why not key off affected rows: MySQL reports the no-op
            // `ON DUPLICATE KEY UPDATE id = id` as a found row, so a duplicate
            // idempotency key would look like a fresh insert. The check below
            // resolves the authoritative id in both cases.
            tx.execute_params(sql.insert, &params)
                .await
                .map_err(fatal)?;
            match raw.idempotency_key {
                None => Ok(id),
                Some(ref ikey) => {
                    let existing = tx
                        .fetch_optional(
                            sql.idempotency_check,
                            &[
                                DbValue::from(raw.tenant_id.as_deref()),
                                DbValue::from(ikey.as_str()),
                            ],
                        )
                        .await
                        .map_err(fatal)?;
                    match existing {
                        Some(row) => Ok(row.get_by_index::<String>(0).unwrap_or(id)),
                        None => Err(fatal(
                            "idempotency conflict race: conflicting row is no longer active",
                        )),
                    }
                }
            }
        }
    }
}

impl<B: DatabaseBackend> SqlJobQueue<B> {
    /// Claims one job matching `queues` (include) or not matching them (exclude).
    async fn dequeue_matching(
        &self,
        worker_id: &str,
        queues: Option<&[String]>,
        exclude: bool,
    ) -> Result<Option<QueuedJob>, JobError> {
        if queues.is_some_and(|names| names.is_empty()) {
            return Ok(None);
        }

        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = JobSql::for_dialect(dialect);
        let lease_duration = self.default_lease_duration;
        let lease_duration_ms = i64::try_from(lease_duration.as_millis()).unwrap_or(i64::MAX);
        let new_lease_token = rume_foundation::id::uuid_v4().to_string();

        match dialect {
            SqlDialect::Postgres | SqlDialect::Sqlite => {
                let row = match queues {
                    Some(names) => {
                        let template = if exclude {
                            sql.dequeue_excluding
                        } else {
                            sql.dequeue_in
                        };
                        let statement = render_in_list(template, dialect, 4, names.len());
                        let mut params = vec![
                            DbValue::from(worker_id),
                            DbValue::from(lease_duration_ms),
                            DbValue::from(new_lease_token.as_str()),
                        ];
                        params.extend(names.iter().map(|name| DbValue::from(name.as_str())));
                        backend
                            .fetch_optional(&statement, &params)
                            .await
                            .map_err(fatal)?
                    }
                    None => backend
                        .fetch_optional(
                            sql.claim,
                            &[
                                DbValue::from(worker_id),
                                DbValue::from(lease_duration_ms),
                                DbValue::from(new_lease_token.as_str()),
                            ],
                        )
                        .await
                        .map_err(fatal)?,
                };
                row.map(|row| {
                    parse_queued_row(
                        &row,
                        lease_duration,
                        RowOverrides {
                            trace_fallback: dialect == SqlDialect::Postgres,
                            ..RowOverrides::default()
                        },
                        &*self.clock,
                    )
                })
                .transpose()
            }
            SqlDialect::MySql => {
                // Why READ COMMITTED: under MySQL's default REPEATABLE READ the
                // claim's `SELECT ... FOR UPDATE SKIP LOCKED` takes gap locks,
                // so concurrent workers skip each other's gaps and can both
                // observe an empty queue even when jobs remain.
                let tx = backend
                    .begin_transaction_with_isolation(
                        rume_data::persistence::TransactionIsolation::ReadCommitted,
                    )
                    .await
                    .map_err(fatal)?;
                let row = match queues {
                    Some(names) => {
                        let template = if exclude {
                            sql.dequeue_excluding
                        } else {
                            sql.dequeue_in
                        };
                        let statement = render_in_list(template, dialect, 1, names.len());
                        let params: Vec<DbValue> = names
                            .iter()
                            .map(|name| DbValue::from(name.as_str()))
                            .collect();
                        tx.fetch_optional(&statement, &params)
                            .await
                            .map_err(fatal)?
                    }
                    None => tx.fetch_optional(sql.claim, &[]).await.map_err(fatal)?,
                };
                let Some(row) = row else {
                    tx.commit().await.map_err(fatal)?;
                    return Ok(None);
                };

                let id: String = row.get_by_index(0).map_err(fatal)?;
                let prev_attempt: i32 = row.get_by_index(3).unwrap_or(0);
                let next_attempt = (prev_attempt + 1).max(1) as u32;
                let claim_update = sql
                    .claim_update
                    .ok_or_else(|| fatal("missing MySQL claim update statement"))?;
                tx.execute_params(
                    claim_update,
                    &[
                        DbValue::from(worker_id),
                        DbValue::from(lease_duration_ms),
                        DbValue::from(new_lease_token.as_str()),
                        DbValue::from(id.as_str()),
                    ],
                )
                .await
                .map_err(fatal)?;
                tx.commit().await.map_err(fatal)?;

                Ok(Some(parse_queued_row(
                    &row,
                    lease_duration,
                    RowOverrides {
                        attempt: Some(next_attempt),
                        assigned_worker: Some(worker_id.to_string()),
                        lease_token: Some(new_lease_token),
                        ..RowOverrides::default()
                    },
                    &*self.clock,
                )?))
            }
        }
    }
}

impl<B: DatabaseBackend> JobQueue for SqlJobQueue<B> {
    fn enqueue_delayed_with_trace<J: Job>(
        &self,
        job: J,
        delay: Duration,
        trace_context: Option<String>,
    ) -> BoxFuture<'_, Result<String, JobError>> {
        match RawJob::from_job(job, trace_context) {
            Ok(raw) => self.enqueue_raw(raw, delay),
            Err(e) => Box::pin(async move { Err(e) }),
        }
    }

    fn enqueue_tx<'a, J: Job, T: DatabaseTransaction + ?Sized>(
        &'a self,
        tx: &'a mut T,
        job: J,
    ) -> BoxFuture<'a, Result<String, JobError>> {
        let trace = job
            .trace_context()
            .or_else(|| rume_observability::TraceContext::current().map(|tc| tc.to_string()));
        let raw = match RawJob::from_job(job, trace) {
            Ok(raw) => raw,
            Err(err) => return Box::pin(async move { Err(err) }),
        };
        Box::pin(async move { enqueue_raw_in_tx(tx, &raw).await })
    }

    fn enqueue_raw_tx<'a, T: DatabaseTransaction + ?Sized>(
        &'a self,
        tx: &'a mut T,
        job: RawJob,
        delay: Duration,
    ) -> BoxFuture<'a, Result<String, JobError>> {
        if !delay.is_zero() {
            return Box::pin(async { Err(JobError::Unsupported("delayed enqueue_raw_tx".into())) });
        }
        Box::pin(async move { enqueue_raw_in_tx(tx, &job).await })
    }

    fn enqueue_raw(&self, job: RawJob, delay: Duration) -> BoxFuture<'_, Result<String, JobError>> {
        let id = rume_foundation::id::uuid_v4().to_string();
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = JobSql::for_dialect(dialect);

        Box::pin(async move {
            let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
            let max_attempts = i32::try_from(job.retry_policy.max_attempts).unwrap_or(i32::MAX);
            let initial_backoff_ms =
                i64::try_from(job.retry_policy.initial_backoff_ms).unwrap_or(i64::MAX);
            let max_backoff_ms = i64::try_from(job.retry_policy.max_backoff_ms).unwrap_or(i64::MAX);
            let timeout_ms = job
                .timeout
                .map(|t| i64::try_from(t.as_millis()).unwrap_or(i64::MAX));

            let params = insert_params(
                dialect,
                &id,
                &job,
                delay_ms,
                max_attempts,
                initial_backoff_ms,
                max_backoff_ms,
                timeout_ms,
            );

            match dialect {
                SqlDialect::Postgres | SqlDialect::Sqlite => {
                    let row = backend
                        .fetch_optional(sql.insert, &params)
                        .await
                        .map_err(fatal)?;
                    if let Some(row) = row {
                        return Ok(row.get_by_index::<String>(0).unwrap_or(id));
                    }
                }
                SqlDialect::MySql => {
                    // See `enqueue_raw_in_tx`: affected rows cannot distinguish
                    // an insert from a no-op duplicate on MySQL.
                    backend
                        .execute_params(sql.insert, &params)
                        .await
                        .map_err(fatal)?;
                    if job.idempotency_key.is_none() {
                        return Ok(id);
                    }
                }
            }

            if let Some(ref ikey) = job.idempotency_key {
                let existing = backend
                    .fetch_optional(
                        sql.idempotency_check,
                        &[
                            DbValue::from(job.tenant_id.as_deref()),
                            DbValue::from(ikey.as_str()),
                        ],
                    )
                    .await
                    .map_err(fatal)?;

                if let Some(row) = existing {
                    let existing_id: String = row.get_by_index(0).map_err(fatal)?;
                    Ok(existing_id)
                } else {
                    Err(JobError::Fatal(
                        "idempotency conflict race: conflicting row is no longer active".into(),
                    ))
                }
            } else {
                Err(JobError::Fatal(
                    "conflict detected but no idempotency key was supplied".into(),
                ))
            }
        })
    }

    fn dequeue(&self) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        // Why: PostgreSQL historically used "default-worker" for the anonymous
        // dequeue while MySQL/SQLite kept the trait default "anonymous".
        let worker_id = match self.backend().dialect() {
            SqlDialect::Postgres => "default-worker",
            SqlDialect::MySql | SqlDialect::Sqlite => "anonymous",
        };
        self.dequeue_for(worker_id)
    }

    fn dequeue_for(&self, worker_id: &str) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        self.dequeue_from(worker_id, None)
    }

    fn dequeue_from(
        &self,
        worker_id: &str,
        queues: Option<&[&str]>,
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        let worker_id = worker_id.to_string();
        let queue_filter: Option<Vec<String>> =
            queues.map(|names| names.iter().map(|name| (*name).to_string()).collect());
        Box::pin(async move {
            self.dequeue_matching(&worker_id, queue_filter.as_deref(), false)
                .await
        })
    }

    fn dequeue_excluding(
        &self,
        worker_id: &str,
        excluded_queues: &[String],
    ) -> BoxFuture<'_, Result<Option<QueuedJob>, JobError>> {
        if excluded_queues.is_empty() {
            return self.dequeue_for(worker_id);
        }
        let worker_id = worker_id.to_string();
        let excluded = excluded_queues.to_vec();
        Box::pin(async move {
            self.dequeue_matching(&worker_id, Some(&excluded), true)
                .await
        })
    }

    fn reclaim_abandoned_jobs(
        &self,
        dead_workers: &[String],
    ) -> BoxFuture<'_, Result<usize, JobError>> {
        let workers = dead_workers.to_vec();
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = JobSql::for_dialect(dialect);
        Box::pin(async move {
            if workers.is_empty() {
                return Ok(0);
            }
            match dialect {
                SqlDialect::Postgres => {
                    // Why: `DbValue` cannot bind arrays, so the single
                    // `assigned_worker = ANY($1)` statement becomes one statement
                    // with an expanded `IN` list and every worker bound.
                    let statement = render_in_list(sql.reap, dialect, 1, workers.len());
                    let params: Vec<DbValue> = workers
                        .iter()
                        .map(|worker| DbValue::from(worker.as_str()))
                        .collect();
                    let affected = backend
                        .execute_params(&statement, &params)
                        .await
                        .map_err(fatal)?;
                    Ok(affected as usize)
                }
                SqlDialect::MySql | SqlDialect::Sqlite => {
                    let tx = backend.begin_transaction().await.map_err(fatal)?;
                    let mut reclaimed = 0usize;
                    for worker in &workers {
                        let affected = tx
                            .execute_params(sql.reap, &[DbValue::from(worker.as_str())])
                            .await
                            .map_err(fatal)?;
                        reclaimed += affected as usize;
                    }
                    tx.commit().await.map_err(fatal)?;
                    Ok(reclaimed)
                }
            }
        })
    }

    fn has_in_flight_jobs_for_workers(
        &self,
        worker_ids: &[String],
    ) -> BoxFuture<'_, Result<bool, JobError>> {
        let workers = worker_ids.to_vec();
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = JobSql::for_dialect(dialect);
        Box::pin(async move {
            // Why: only PostgreSQL's original queue implemented this probe; the
            // MySQL/SQLite queues kept the trait default (`false`).
            let Some(template) = sql.has_in_flight else {
                return Ok(false);
            };
            if workers.is_empty() {
                return Ok(false);
            }
            let statement = render_in_list(template, dialect, 1, workers.len());
            let params: Vec<DbValue> = workers
                .iter()
                .map(|worker| DbValue::from(worker.as_str()))
                .collect();
            let row = backend
                .fetch_one(&statement, &params)
                .await
                .map_err(fatal)?;
            Ok(row.get_by_index::<bool>(0).unwrap_or(false))
        })
    }

    fn ack(
        &self,
        job_id: &str,
        lease_token: &rume_data::coordination::LeaseToken,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let job_id = job_id.to_string();
        let lease_token = lease_token.as_str().to_string();
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let affected = backend
                .execute_params(
                    sql.ack,
                    &[
                        DbValue::from(job_id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(fatal)?;
            if affected == 0 {
                return Err(JobError::Fatal(format!(
                    "cannot ack job {job_id}: lease lost, expired, or invalid token"
                )));
            }
            Ok(())
        })
    }

    fn nack(
        &self,
        job: QueuedJob,
        lease_token: &str,
        delay: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let lease_token = lease_token.to_string();
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
            let affected = backend
                .execute_params(
                    sql.nack,
                    &[
                        DbValue::from(delay_ms),
                        DbValue::from(job.id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(fatal)?;
            if affected == 0 {
                return Err(JobError::Fatal(format!(
                    "cannot nack job {}: lease lost, expired, or invalid token",
                    job.id
                )));
            }
            Ok(())
        })
    }

    fn defer(
        &self,
        job: QueuedJob,
        lease_token: &str,
        delay: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let lease_token = lease_token.to_string();
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let delay_ms = i64::try_from(delay.as_millis()).unwrap_or(i64::MAX);
            let affected = backend
                .execute_params(
                    sql.defer,
                    &[
                        DbValue::from(delay_ms),
                        DbValue::from(job.id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(fatal)?;
            if affected == 0 {
                return Err(JobError::Fatal(format!(
                    "cannot defer job {}: lease lost, expired, or invalid token",
                    job.id
                )));
            }
            Ok(())
        })
    }

    fn dead_letter(
        &self,
        job: QueuedJob,
        lease_token: &str,
        reason: String,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let lease_token = lease_token.to_string();
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let affected = backend
                .execute_params(
                    sql.dead_letter,
                    &[
                        DbValue::from(reason),
                        DbValue::from(job.id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(fatal)?;
            if affected == 0 {
                return Err(JobError::Fatal(format!(
                    "cannot dead_letter job {}: lease lost, expired, or invalid token",
                    job.id
                )));
            }
            Ok(())
        })
    }

    fn renew_lease(
        &self,
        job_id: &str,
        lease_token: &rume_data::coordination::LeaseToken,
        extension: Duration,
    ) -> BoxFuture<'_, Result<(), JobError>> {
        let job_id = job_id.to_string();
        let lease_token = lease_token.as_str().to_string();
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let extension_ms = i64::try_from(extension.as_millis()).unwrap_or(i64::MAX);
            let affected = backend
                .execute_params(
                    sql.renew_lease,
                    &[
                        DbValue::from(extension_ms),
                        DbValue::from(job_id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(fatal)?;
            if affected == 0 {
                return Err(JobError::Fatal(format!(
                    "cannot renew lease for job {job_id}: invalid lease token or job no longer in flight"
                )));
            }
            Ok(())
        })
    }

    fn pending_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_one(sql.pending_count, &[])
                .await
                .map_err(fatal)?;
            Ok(row.get_by_index::<i64>(0).unwrap_or(0) as usize)
        })
    }

    fn dead_letter_count(&self) -> BoxFuture<'_, Result<usize, JobError>> {
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_one(sql.dead_letter_count, &[])
                .await
                .map_err(fatal)?;
            Ok(row.get_by_index::<i64>(0).unwrap_or(0) as usize)
        })
    }

    fn list_dead_letters(&self, limit: usize) -> BoxFuture<'_, Result<Vec<QueuedJob>, JobError>> {
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = JobSql::for_dialect(dialect);
        let lease_duration = self.default_lease_duration;
        Box::pin(async move {
            let rows = backend
                .fetch_all(sql.list_dead_letters, &[DbValue::from(limit as i64)])
                .await
                .map_err(fatal)?;
            rows.iter()
                .map(|row| {
                    parse_queued_row(
                        row,
                        lease_duration,
                        RowOverrides {
                            available_at_now: dialect == SqlDialect::Postgres,
                            ..RowOverrides::default()
                        },
                        &*self.clock,
                    )
                })
                .collect()
        })
    }

    fn purge_completed(&self, retention: Duration) -> BoxFuture<'_, Result<u64, JobError>> {
        /// Rows deleted per statement; matches the `LIMIT` baked into `jobs_purge.sql`.
        const PURGE_BATCH_SIZE: u64 = 1000;

        let retention_ms = i64::try_from(retention.as_millis()).unwrap_or(i64::MAX);
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            // Why: delete in bounded batches instead of marking rows `purged` forever. A
            // single unbounded DELETE would hold locks for an arbitrarily long time.
            let mut total = 0u64;
            loop {
                let affected = backend
                    .execute_params(sql.purge, &[DbValue::from(retention_ms)])
                    .await
                    .map_err(fatal)?;
                total = total.saturating_add(affected);
                if affected < PURGE_BATCH_SIZE {
                    return Ok(total);
                }
            }
        })
    }

    fn replay_dead_letter(&self, job_id: &str) -> BoxFuture<'_, Result<(), JobError>> {
        let job_id = job_id.to_string();
        let backend = self.backend();
        let sql = JobSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let affected = backend
                .execute_params(sql.replay_dead_letter, &[DbValue::from(job_id.as_str())])
                .await
                .map_err(fatal)?;
            if affected == 0 {
                return Err(JobError::Fatal(format!(
                    "dead letter job {job_id} not found or not in dead_letter status"
                )));
            }
            Ok(())
        })
    }
}
