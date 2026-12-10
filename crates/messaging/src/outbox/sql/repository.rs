//! `OutboxRepository` / `TransactionalOutbox` implementations for [`SqlOutboxRepository`].

use rume_data::persistence::backend::{
    DatabaseBackend, DatabaseTransaction, DbValue, TransactionIsolation,
};
use rume_foundation::sql::SqlDialect;

use crate::outbox::error::OutboxError;
use crate::outbox::message::{OutboxMessage, OutboxStatus};
use crate::outbox::repository::{BoxFuture, OutboxRepository, TransactionalOutbox};

use super::{
    OutboxSql, SqlOutboxRepository, outbox_insert_params, parse_outbox_row,
    render_claim_lease_batch, repo_err,
};

/// Upper bound on any outbox lease/extension in milliseconds (365 days).
pub(crate) const MAX_OUTBOX_LEASE_MS: i64 = 365 * 24 * 60 * 60 * 1000;

/// Rows per Postgres lease-batch statement (two bind parameters per row).
const POSTGRES_CLAIM_LEASE_CHUNK: usize = 30_000;

impl<B: DatabaseBackend> OutboxRepository for SqlOutboxRepository<B> {
    fn save(&self, msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        let params = outbox_insert_params(backend.dialect(), &msg);
        Box::pin(async move {
            backend
                .execute_params(sql.insert, &params)
                .await
                .map_err(repo_err)?;
            Ok(())
        })
    }

    fn fetch_pending(
        &self,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = OutboxSql::for_dialect(dialect);
        Box::pin(async move {
            let rows = backend
                .fetch_all(
                    sql.fetch_pending,
                    &[DbValue::from(i64::try_from(limit).unwrap_or(i64::MAX))],
                )
                .await
                .map_err(repo_err)?;
            rows.iter()
                .map(|row| parse_outbox_row(row, dialect))
                .collect()
        })
    }

    fn claim_pending_with_lease(
        &self,
        limit: usize,
        lease_duration_ms: u64,
    ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = OutboxSql::for_dialect(dialect);
        Box::pin(async move {
            // Why: SQLite claims under `BEGIN IMMEDIATE` so the write lock is taken before
            // the read snapshot (a deferred `SELECT` then `UPDATE` upgrade can fail with
            // `SQLITE_BUSY_SNAPSHOT` without waiting on `busy_timeout`).
            let tx = match dialect {
                SqlDialect::Sqlite => backend.begin_immediate_transaction().await,
                // Why: `FOR UPDATE SKIP LOCKED` under MySQL's default REPEATABLE READ takes
                // gap locks that serialize unrelated claimers; READ COMMITTED avoids them.
                SqlDialect::MySql => {
                    backend
                        .begin_transaction_with_isolation(TransactionIsolation::ReadCommitted)
                        .await
                }
                SqlDialect::Postgres => backend.begin_transaction().await,
            }
            .map_err(repo_err)?;

            // Why: clamp uniformly on every dialect so an oversized `u64` lease never wraps
            // negative and stays far below BIGINT overflow (365 days is already beyond any
            // useful lease).
            let lease_ms = i64::try_from(lease_duration_ms)
                .unwrap_or(i64::MAX)
                .min(MAX_OUTBOX_LEASE_MS);

            let rows = tx
                .fetch_all(
                    sql.claim,
                    &[DbValue::from(i64::try_from(limit).unwrap_or(i64::MAX))],
                )
                .await
                .map_err(repo_err)?;

            let mut claimed = Vec::with_capacity(rows.len());
            let mut postgres_leases: Vec<(String, String)> = Vec::new();
            for row in &rows {
                let mut msg = parse_outbox_row(row, dialect)?;
                let token = rume_foundation::id::uuid_v4().to_string();
                match dialect {
                    SqlDialect::Postgres => {
                        // Why: PostgreSQL batches the lease update after the loop (one
                        // statement for the whole claim), so only collect the pair here.
                        postgres_leases.push((msg.id.clone(), token.clone()));
                    }
                    SqlDialect::MySql => {
                        let affected = tx
                            .execute_params(
                                sql.claim_lease,
                                &[
                                    DbValue::from(token.as_str()),
                                    DbValue::from(lease_ms),
                                    DbValue::from(msg.id.as_str()),
                                ],
                            )
                            .await
                            .map_err(repo_err)?;
                        if affected == 0 {
                            // The row left the claimable state concurrently.
                            continue;
                        }
                        let expiry_sql = sql.select_lease_expires_at.ok_or_else(|| {
                            OutboxError::Repository(
                                "missing MySQL lease expiry statement".to_string(),
                            )
                        })?;
                        // Why: `lease_expires_at` is `BIGINT UNSIGNED`; decode straight into
                        // `u64` instead of going through a signed scalar.
                        let exp: u64 = tx
                            .fetch_one(expiry_sql, &[DbValue::from(msg.id.as_str())])
                            .await
                            .map_err(repo_err)?
                            .get_by_index(0)
                            .map_err(repo_err)?;
                        msg.lease_expires_at = Some(exp);
                    }
                    SqlDialect::Sqlite => {
                        // Why: `fetch_optional` rather than `fetch_one` so a row whose state
                        // changed outside the `status = 'pending'` predicate is skipped
                        // defensively instead of aborting the whole batch.
                        let Some(updated) = tx
                            .fetch_optional(
                                sql.claim_lease,
                                &[
                                    DbValue::from(token.as_str()),
                                    DbValue::from(lease_ms),
                                    DbValue::from(msg.id.as_str()),
                                ],
                            )
                            .await
                            .map_err(repo_err)?
                        else {
                            continue;
                        };
                        let exp: i64 = updated.get_by_index(0).unwrap_or(0);
                        msg.lease_expires_at = Some(exp as u64);
                    }
                }
                msg.status = OutboxStatus::InFlight;
                msg.lease_token = Some(token);
                claimed.push(msg);
            }

            if dialect == SqlDialect::Postgres && !postgres_leases.is_empty() {
                // Why: one `UPDATE ... FROM (VALUES ...)` per chunk is O(1) statements
                // instead of one round-trip per claimed message. PostgreSQL rejects a
                // statement above 65,535 bind parameters and each lease row binds two,
                // so chunks stay at 30,000 rows (60,001 parameters).
                let mut expiry_by_id =
                    std::collections::HashMap::with_capacity(postgres_leases.len());
                for chunk in postgres_leases.chunks(POSTGRES_CLAIM_LEASE_CHUNK) {
                    let statement = render_claim_lease_batch(sql.claim_lease, chunk.len());
                    let mut params = Vec::with_capacity(1 + chunk.len() * 2);
                    params.push(DbValue::from(lease_ms));
                    for (id, token) in chunk {
                        params.push(DbValue::from(id.as_str()));
                        params.push(DbValue::from(token.as_str()));
                    }
                    let updated = tx.fetch_all(&statement, &params).await.map_err(repo_err)?;
                    for row in updated {
                        let id: String = row.get_by_index(0).map_err(repo_err)?;
                        let expiry: i64 = row.get_by_index(1).unwrap_or(0);
                        expiry_by_id.insert(id, expiry.max(0) as u64);
                    }
                }
                // Why: a row whose lease update returned nothing is no longer
                // claimable (state changed concurrently); handing it out with no
                // lease expiry would let a second relay claim it too.
                claimed.retain_mut(|msg| {
                    msg.lease_expires_at = expiry_by_id.get(&msg.id).copied();
                    msg.lease_expires_at.is_some()
                });
            }

            tx.commit().await.map_err(repo_err)?;
            Ok(claimed)
        })
    }

    fn renew_outbox_lease(
        &self,
        id: &str,
        lease_token: &str,
        extension_ms: u64,
    ) -> BoxFuture<'_, Result<(), OutboxError>> {
        let id = id.to_string();
        let lease_token = lease_token.to_string();
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let res = backend
                .execute_params(
                    sql.renew_lease,
                    &[
                        // Why: a `u64` larger than `i64::MAX` would wrap negative and
                        // shorten (or invalidate) the lease instead of extending it.
                        DbValue::from(
                            i64::try_from(extension_ms)
                                .unwrap_or(i64::MAX)
                                .min(MAX_OUTBOX_LEASE_MS),
                        ),
                        DbValue::from(id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(repo_err)?;
            if res == 0 {
                return Err(OutboxError::Repository(format!(
                    "cannot renew lease: message {id} not in flight, lease expired, or token mismatch"
                )));
            }
            Ok(())
        })
    }

    fn mark_published(
        &self,
        id: &str,
        lease_token: &str,
    ) -> BoxFuture<'_, Result<(), OutboxError>> {
        let id = id.to_string();
        let lease_token = lease_token.to_string();
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let res = backend
                .execute_params(
                    sql.mark_published,
                    &[
                        DbValue::from(id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(repo_err)?;
            if res == 0 {
                return Err(OutboxError::Repository(format!(
                    "cannot mark published: message {id} not in flight, lease expired, or token mismatch"
                )));
            }
            Ok(())
        })
    }

    fn mark_failed_with_max_retries(
        &self,
        id: &str,
        lease_token: &str,
        error: String,
        max_retries: u32,
    ) -> BoxFuture<'_, Result<(), OutboxError>> {
        let id = id.to_string();
        let lease_token = lease_token.to_string();
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_optional(
                    sql.select_retry_count,
                    &[
                        DbValue::from(id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(repo_err)?;
            let Some(row) = row else {
                return Err(OutboxError::Repository(format!(
                    "cannot mark failed: message {id} not in flight, lease expired, or token mismatch"
                )));
            };
            let current_retry: i32 = row.get_by_index(0).unwrap_or(0);
            let (retry_count, status, backoff_secs) =
                crate::outbox::compute_outbox_retry_state(current_retry, max_retries);

            let res = backend
                .execute_params(
                    sql.mark_failed,
                    &[
                        DbValue::from(status),
                        DbValue::from(retry_count),
                        DbValue::from(error),
                        DbValue::from(backoff_secs),
                        DbValue::from(id.as_str()),
                        DbValue::from(lease_token.as_str()),
                    ],
                )
                .await
                .map_err(repo_err)?;
            if res == 0 {
                return Err(OutboxError::Repository(format!(
                    "cannot mark failed: message {id} not in flight, lease expired, or token mismatch"
                )));
            }
            Ok(())
        })
    }

    fn recover_expired_claims(
        &self,
        max_lease_age_secs: u64,
    ) -> BoxFuture<'_, Result<usize, OutboxError>> {
        self.recover_expired_claims_with_max_retries(max_lease_age_secs, 5)
    }

    fn recover_expired_claims_with_max_retries(
        &self,
        _max_lease_age_secs: u64,
        max_retries: u32,
    ) -> BoxFuture<'_, Result<usize, OutboxError>> {
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = OutboxSql::for_dialect(dialect);
        let max_retries_i32 = i32::try_from(max_retries).unwrap_or(i32::MAX);
        // Why: the MySQL recovery statement references `?` twice (status and
        // last_error CASE arms) while PostgreSQL/SQLite reference it once.
        let params: Vec<DbValue> = match dialect {
            SqlDialect::MySql => vec![
                DbValue::from(max_retries_i32),
                DbValue::from(max_retries_i32),
            ],
            SqlDialect::Postgres | SqlDialect::Sqlite => vec![DbValue::from(max_retries_i32)],
        };
        Box::pin(async move {
            let res = backend
                .execute_params(sql.recover, &params)
                .await
                .map_err(repo_err)?;
            Ok(res as usize)
        })
    }

    fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_one(sql.pending_count, &[])
                .await
                .map_err(repo_err)?;
            Ok(row.get_by_index::<i64>(0).unwrap_or(0) as usize)
        })
    }

    fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_one(sql.published_count, &[])
                .await
                .map_err(repo_err)?;
            Ok(row.get_by_index::<i64>(0).unwrap_or(0) as usize)
        })
    }

    fn failed_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let row = backend
                .fetch_one(sql.failed_count, &[])
                .await
                .map_err(repo_err)?;
            Ok(row.get_by_index::<i64>(0).unwrap_or(0) as usize)
        })
    }

    fn fetch_failed(&self, limit: usize) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        let backend = self.backend();
        let dialect = backend.dialect();
        let sql = OutboxSql::for_dialect(dialect);
        Box::pin(async move {
            let rows = backend
                .fetch_all(
                    sql.fetch_failed,
                    &[DbValue::from(i64::try_from(limit).unwrap_or(i64::MAX))],
                )
                .await
                .map_err(repo_err)?;
            rows.iter()
                .map(|row| parse_outbox_row(row, dialect))
                .collect()
        })
    }

    fn reprocess_failed(&self, id: &str) -> BoxFuture<'_, Result<(), OutboxError>> {
        let id = id.to_string();
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let res = backend
                .execute_params(sql.reprocess_failed, &[DbValue::from(id.as_str())])
                .await
                .map_err(repo_err)?;
            if res == 0 {
                return Err(OutboxError::Repository(format!(
                    "message {id} not found in failed status"
                )));
            }
            Ok(())
        })
    }

    fn purge_published(
        &self,
        older_than_secs: u64,
        limit: usize,
    ) -> BoxFuture<'_, Result<usize, OutboxError>> {
        let backend = self.backend();
        let sql = OutboxSql::for_dialect(backend.dialect());
        Box::pin(async move {
            let res = backend
                .execute_params(
                    sql.purge_published,
                    &[
                        DbValue::from(i64::try_from(older_than_secs).unwrap_or(i64::MAX)),
                        DbValue::from(i64::try_from(limit).unwrap_or(i64::MAX)),
                    ],
                )
                .await
                .map_err(repo_err)?;
            Ok(res as usize)
        })
    }
}

impl<B: DatabaseBackend> TransactionalOutbox<B::Transaction> for SqlOutboxRepository<B> {
    fn save_tx<'a>(
        &'a self,
        tx: &'a B::Transaction,
        message: OutboxMessage,
    ) -> BoxFuture<'a, Result<(), OutboxError>> {
        let sql = OutboxSql::for_dialect(self.backend().dialect()).insert;
        let params = outbox_insert_params(self.backend().dialect(), &message);
        Box::pin(async move {
            tx.execute_params(sql, &params).await.map_err(repo_err)?;
            Ok(())
        })
    }
}
