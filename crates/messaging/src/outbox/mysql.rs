//! MySQL [`OutboxRepository`] and [`TransactionalOutbox`] implementations.

use sqlx::mysql::MySqlRow;
use sqlx::{Acquire, Row};
use uuid::Uuid;

use rume_data::persistence::mysql::{MysqlBackend, MysqlTransaction};

use crate::outbox::{
    BoxFuture as OutboxFuture, OutboxError, OutboxMessage, OutboxRepository, OutboxStatus,
    TransactionalOutbox,
};
use crate::sql_row::optional;

const MYSQL_SET_ISOLATION_LEVEL_SQL: &str = rume_data::sql::MYSQL_SET_ISOLATION_LEVEL;
const OUTBOX_CLAIM_SQL: &str = rume_data::sql::MYSQL_OUTBOX_CLAIM;
// Why: `fetch_pending` is a non-claiming read inspection path, whereas
// `claim_pending_with_lease` owns `FOR UPDATE SKIP LOCKED`. Using a plain
// `SELECT` keeps `fetch_pending` from acquiring row locks or skipping rows
// currently locked by concurrent claim transactions.
const OUTBOX_FETCH_PENDING_SQL: &str = rume_data::sql::MYSQL_OUTBOX_FETCH_PENDING;
const INSERT_OUTBOX_SQL: &str = rume_data::sql::MYSQL_OUTBOX_INSERT;
const OUTBOX_RECOVER_SQL: &str = rume_data::sql::MYSQL_OUTBOX_RECOVER;
const MYSQL_OUTBOX_CLAIM_LEASE_SQL: &str = rume_data::sql::MYSQL_OUTBOX_CLAIM_LEASE;
const MYSQL_OUTBOX_SELECT_LEASE_EXPIRES_AT_SQL: &str =
    rume_data::sql::MYSQL_OUTBOX_SELECT_LEASE_EXPIRES_AT;
const MYSQL_OUTBOX_RENEW_LEASE_SQL: &str = rume_data::sql::MYSQL_OUTBOX_RENEW_LEASE;
const MYSQL_OUTBOX_MARK_PUBLISHED_SQL: &str = rume_data::sql::MYSQL_OUTBOX_MARK_PUBLISHED;
const MYSQL_OUTBOX_SELECT_RETRY_COUNT_SQL: &str = rume_data::sql::MYSQL_OUTBOX_SELECT_RETRY_COUNT;
const MYSQL_OUTBOX_MARK_FAILED_SQL: &str = rume_data::sql::MYSQL_OUTBOX_MARK_FAILED;
const MYSQL_OUTBOX_PENDING_COUNT_SQL: &str = rume_data::sql::MYSQL_OUTBOX_PENDING_COUNT;
const MYSQL_OUTBOX_PUBLISHED_COUNT_SQL: &str = rume_data::sql::MYSQL_OUTBOX_PUBLISHED_COUNT;
const MYSQL_OUTBOX_FAILED_COUNT_SQL: &str = rume_data::sql::MYSQL_OUTBOX_FAILED_COUNT;
const MYSQL_OUTBOX_FETCH_FAILED_SQL: &str = rume_data::sql::MYSQL_OUTBOX_FETCH_FAILED;
const MYSQL_OUTBOX_REPROCESS_FAILED_SQL: &str = rume_data::sql::MYSQL_OUTBOX_REPROCESS_FAILED;
const MYSQL_OUTBOX_PURGE_PUBLISHED_SQL: &str = rume_data::sql::MYSQL_OUTBOX_PURGE_PUBLISHED;

fn parse_mysql_outbox_row(row: &MySqlRow) -> Result<OutboxMessage, OutboxError> {
    let id: String = row
        .try_get("id")
        .map_err(|e| OutboxError::Repository(e.to_string()))?;
    let event_type: String = row
        .try_get("event_type")
        .map_err(|e| OutboxError::Repository(e.to_string()))?;
    let payload: Vec<u8> = row
        .try_get("payload")
        .map_err(|e| OutboxError::Repository(e.to_string()))?;
    let status_str: String = row
        .try_get("status")
        .map_err(|e| OutboxError::Repository(e.to_string()))?;
    let status = match status_str.as_str() {
        "pending" => OutboxStatus::Pending,
        "inflight" | "in_flight" => OutboxStatus::InFlight,
        "published" => OutboxStatus::Published,
        "failed" => OutboxStatus::Failed,
        _ => OutboxStatus::Pending,
    };
    let retry_count: i32 = row.try_get("retry_count").unwrap_or(0);
    let last_error: Option<String> = optional(row, "last_error");
    let created_at: u64 = row
        .try_get("created_at")
        .map_err(|e| OutboxError::Repository(e.to_string()))?;
    let next_retry_at: Option<u64> = optional(row, "next_retry_at");
    let lease_token: Option<String> = optional(row, "lease_token");
    let lease_expires_at: Option<u64> = optional(row, "lease_expires_at");
    let trace_context: Option<String> = optional(row, "trace_context");

    Ok(OutboxMessage {
        id,
        event_type,
        payload,
        status,
        retry_count: retry_count as u32,
        last_error,
        created_at,
        next_retry_at,
        lease_token,
        lease_expires_at,
        trace_context,
    })
}

impl OutboxRepository for MysqlBackend {
    fn save(&self, msg: OutboxMessage) -> OutboxFuture<'_, Result<(), OutboxError>> {
        Box::pin(async move {
            let status = match msg.status {
                OutboxStatus::Pending => "pending",
                OutboxStatus::InFlight => "inflight",
                OutboxStatus::Published => "published",
                OutboxStatus::Failed => "failed",
            };
            sqlx::query(INSERT_OUTBOX_SQL)
                .bind(&msg.id)
                .bind(&msg.event_type)
                .bind(&msg.payload)
                .bind(status)
                .bind(msg.retry_count as i32)
                .bind(msg.created_at)
                .bind(&msg.last_error)
                .bind(msg.next_retry_at)
                .bind(&msg.lease_token)
                .bind(msg.lease_expires_at)
                .bind(&msg.trace_context)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;
            Ok(())
        })
    }

    fn fetch_pending(
        &self,
        limit: usize,
    ) -> OutboxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        Box::pin(async move {
            let rows = sqlx::query(OUTBOX_FETCH_PENDING_SQL)
                .bind(limit as i64)
                .fetch_all(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let mut messages = Vec::with_capacity(rows.len());
            for row in &rows {
                messages.push(parse_mysql_outbox_row(row)?);
            }
            Ok(messages)
        })
    }

    fn claim_pending_with_lease(
        &self,
        limit: usize,
        lease_duration_secs: u64,
    ) -> OutboxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        Box::pin(async move {
            let mut conn = self
                .pool()
                .acquire()
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;
            sqlx::query(MYSQL_SET_ISOLATION_LEVEL_SQL)
                .execute(&mut *conn)
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;
            let mut tx = conn
                .begin()
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let rows = sqlx::query(OUTBOX_CLAIM_SQL)
                .bind(limit as i64)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let mut claimed = Vec::with_capacity(rows.len());
            for row in &rows {
                let mut msg = parse_mysql_outbox_row(row)?;
                let token = Uuid::new_v4().to_string();
                sqlx::query(MYSQL_OUTBOX_CLAIM_LEASE_SQL)
                    .bind(&token)
                    .bind(lease_duration_secs as i64)
                    .bind(&msg.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| OutboxError::Repository(e.to_string()))?;

                // NOTE: `lease_expires_at` is a MySQL `BIGINT UNSIGNED` column; decode into `u64` (not `i64`).
                let exp: u64 = sqlx::query_scalar(MYSQL_OUTBOX_SELECT_LEASE_EXPIRES_AT_SQL)
                    .bind(&msg.id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|e| OutboxError::Repository(e.to_string()))?;

                msg.status = OutboxStatus::InFlight;
                msg.lease_token = Some(token);
                msg.lease_expires_at = Some(exp);
                claimed.push(msg);
            }

            tx.commit()
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            Ok(claimed)
        })
    }

    fn renew_outbox_lease(
        &self,
        id: &str,
        lease_token: &str,
        extension_secs: u64,
    ) -> OutboxFuture<'_, Result<(), OutboxError>> {
        let id_str = id.to_string();
        let token_str = lease_token.to_string();
        Box::pin(async move {
            let res = sqlx::query(MYSQL_OUTBOX_RENEW_LEASE_SQL)
                .bind(extension_secs as i64)
                .bind(&id_str)
                .bind(&token_str)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            if res.rows_affected() == 0 {
                return Err(OutboxError::Repository(format!(
                    "cannot renew lease: message {id_str} not in flight, lease expired, or token mismatch"
                )));
            }

            Ok(())
        })
    }

    fn mark_published(
        &self,
        id: &str,
        lease_token: &str,
    ) -> OutboxFuture<'_, Result<(), OutboxError>> {
        let id_str = id.to_string();
        let token_str = lease_token.to_string();
        Box::pin(async move {
            let res = sqlx::query(MYSQL_OUTBOX_MARK_PUBLISHED_SQL)
                .bind(&id_str)
                .bind(&token_str)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            if res.rows_affected() == 0 {
                return Err(OutboxError::Repository(format!(
                    "cannot mark published: message {id_str} not in flight, lease expired, or token mismatch"
                )));
            }
            Ok(())
        })
    }

    fn mark_failed(
        &self,
        id: &str,
        lease_token: &str,
        error: String,
    ) -> OutboxFuture<'_, Result<(), OutboxError>> {
        self.mark_failed_with_max_retries(id, lease_token, error, 5)
    }

    fn mark_failed_with_max_retries(
        &self,
        id: &str,
        lease_token: &str,
        error: String,
        max_retries: u32,
    ) -> OutboxFuture<'_, Result<(), OutboxError>> {
        let id_str = id.to_string();
        let token_str = lease_token.to_string();
        Box::pin(async move {
            let row = sqlx::query(MYSQL_OUTBOX_SELECT_RETRY_COUNT_SQL)
                .bind(&id_str)
                .bind(&token_str)
                .fetch_optional(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let Some(row) = row else {
                return Err(OutboxError::Repository(format!(
                    "cannot mark failed: message {id_str} not in flight, lease expired, or token mismatch"
                )));
            };

            let current_retry: i32 = row.try_get(0).unwrap_or(0);
            let (retry_count, status, backoff_secs) =
                crate::outbox::compute_outbox_retry_state(current_retry, max_retries);

            let res = sqlx::query(MYSQL_OUTBOX_MARK_FAILED_SQL)
                .bind(status)
                .bind(retry_count)
                .bind(&error)
                .bind(backoff_secs)
                .bind(&id_str)
                .bind(&token_str)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            if res.rows_affected() == 0 {
                return Err(OutboxError::Repository(format!(
                    "cannot mark failed: message {id_str} not in flight, lease expired, or token mismatch"
                )));
            }

            Ok(())
        })
    }

    fn recover_expired_claims(
        &self,
        max_lease_age_secs: u64,
    ) -> OutboxFuture<'_, Result<usize, OutboxError>> {
        self.recover_expired_claims_with_max_retries(max_lease_age_secs, 5)
    }

    fn recover_expired_claims_with_max_retries(
        &self,
        _max_lease_age_secs: u64,
        max_retries: u32,
    ) -> OutboxFuture<'_, Result<usize, OutboxError>> {
        let max_retries_i32 = i32::try_from(max_retries).unwrap_or(i32::MAX);
        Box::pin(async move {
            let res = sqlx::query(OUTBOX_RECOVER_SQL)
                .bind(max_retries_i32)
                .bind(max_retries_i32)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            Ok(res.rows_affected() as usize)
        })
    }

    fn pending_count(&self) -> OutboxFuture<'_, Result<usize, OutboxError>> {
        Box::pin(async move {
            let row = sqlx::query(MYSQL_OUTBOX_PENDING_COUNT_SQL)
                .fetch_one(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let count: i64 = row.try_get(0).unwrap_or(0);
            Ok(count as usize)
        })
    }

    fn published_count(&self) -> OutboxFuture<'_, Result<usize, OutboxError>> {
        Box::pin(async move {
            let row = sqlx::query(MYSQL_OUTBOX_PUBLISHED_COUNT_SQL)
                .fetch_one(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let count: i64 = row.try_get(0).unwrap_or(0);
            Ok(count as usize)
        })
    }

    fn failed_count(&self) -> OutboxFuture<'_, Result<usize, OutboxError>> {
        Box::pin(async move {
            let row = sqlx::query(MYSQL_OUTBOX_FAILED_COUNT_SQL)
                .fetch_one(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let count: i64 = row.try_get(0).unwrap_or(0);
            Ok(count as usize)
        })
    }

    fn fetch_failed(
        &self,
        limit: usize,
    ) -> OutboxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
        Box::pin(async move {
            let rows = sqlx::query(MYSQL_OUTBOX_FETCH_FAILED_SQL)
                .bind(limit as i64)
                .fetch_all(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            let mut messages = Vec::with_capacity(rows.len());
            for row in &rows {
                messages.push(parse_mysql_outbox_row(row)?);
            }
            Ok(messages)
        })
    }

    fn reprocess_failed(&self, id: &str) -> OutboxFuture<'_, Result<(), OutboxError>> {
        let id_str = id.to_string();
        Box::pin(async move {
            let res = sqlx::query(MYSQL_OUTBOX_REPROCESS_FAILED_SQL)
                .bind(&id_str)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            if res.rows_affected() == 0 {
                return Err(OutboxError::Repository(format!(
                    "message {id_str} not found in failed status"
                )));
            }
            Ok(())
        })
    }

    fn purge_published(
        &self,
        older_than_secs: u64,
        limit: usize,
    ) -> OutboxFuture<'_, Result<usize, OutboxError>> {
        Box::pin(async move {
            let res = sqlx::query(MYSQL_OUTBOX_PURGE_PUBLISHED_SQL)
                .bind(older_than_secs as i64)
                .bind(limit as i64)
                .execute(self.pool())
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            Ok(res.rows_affected() as usize)
        })
    }
}

impl TransactionalOutbox<MysqlTransaction> for MysqlBackend {
    fn save_tx<'a>(
        &'a self,
        tx: &'a MysqlTransaction,
        msg: OutboxMessage,
    ) -> OutboxFuture<'a, Result<(), OutboxError>> {
        Box::pin(async move {
            let status = match msg.status {
                OutboxStatus::Pending => "pending",
                OutboxStatus::InFlight => "inflight",
                OutboxStatus::Published => "published",
                OutboxStatus::Failed => "failed",
            };
            let mut guard = tx.raw_tx().lock().await;
            let active_tx = guard
                .as_mut()
                .ok_or_else(|| OutboxError::Repository("transaction already resolved".into()))?;

            sqlx::query(INSERT_OUTBOX_SQL)
                .bind(&msg.id)
                .bind(&msg.event_type)
                .bind(&msg.payload)
                .bind(status)
                .bind(msg.retry_count as i32)
                .bind(msg.created_at)
                .bind(&msg.last_error)
                .bind(msg.next_retry_at)
                .bind(&msg.lease_token)
                .bind(msg.lease_expires_at)
                .bind(&msg.trace_context)
                .execute(&mut **active_tx)
                .await
                .map_err(|e| OutboxError::Repository(e.to_string()))?;

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_and_mysql_outbox_fetch_pending_sql_omits_for_update_skip_locked() {
        let fetch_upper = OUTBOX_FETCH_PENDING_SQL.to_ascii_uppercase();
        let claim_upper = OUTBOX_CLAIM_SQL.to_ascii_uppercase();

        assert!(
            !fetch_upper.contains("FOR UPDATE"),
            "OUTBOX_FETCH_PENDING_SQL must omit FOR UPDATE: {OUTBOX_FETCH_PENDING_SQL}"
        );
        assert!(
            !fetch_upper.contains("SKIP LOCKED"),
            "OUTBOX_FETCH_PENDING_SQL must omit SKIP LOCKED: {OUTBOX_FETCH_PENDING_SQL}"
        );
        assert!(
            claim_upper.contains("FOR UPDATE SKIP LOCKED"),
            "OUTBOX_CLAIM_SQL must retain FOR UPDATE SKIP LOCKED: {OUTBOX_CLAIM_SQL}"
        );
    }
}
