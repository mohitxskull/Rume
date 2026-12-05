//! One [`DatabaseBackend`]-generic implementation of the outbox repository.
//!
//! The execution seam moved from raw `sqlx` pools to the `DatabaseBackend` /
//! `DatabaseTransaction` traits. Every query is the same SQL asset the former
//! per-dialect modules used (owned by `rume-messaging` under
//! `crates/messaging/sql/`), with one exception: PostgreSQL's batch
//! `UPDATE ... FROM unnest($1::text[], $2::text[])` lease claim cannot bind
//! arrays through [`DbValue`], so it runs one batched
//! `UPDATE ... FROM (VALUES ...)` statement whose placeholder list is expanded
//! from the bound parameters.
//!
//! The concrete `rume_data` backends keep their `OutboxRepository` /
//! `TransactionalOutbox` implementations through the forwarding shims in
//! `compat`, so the public API (`backend.save(msg)`, `pool.claim_pending()`, ...)
//! is unchanged.
//!
//! Two execution details differ because [`DatabaseBackend`] exposes no
//! connection-level hooks: MySQL claims no longer set `READ COMMITTED` on the
//! claiming connection (`FOR UPDATE SKIP LOCKED` still claims correctly under the
//! server default, but more gap locks can be held), and SQLite claims use
//! `begin_immediate_transaction`, which applies the backend's migration busy
//! timeout (60s) instead of the pool default (5s) while waiting for the write lock.

mod compat;
mod repository;

#[cfg(test)]
mod tests;

use rume_data::persistence::backend::{DatabaseBackend, DbValue};
use rume_data::persistence::{DbRow, FromDbValue};
use rume_foundation::sql::SqlDialect;

use crate::outbox::message::{OutboxMessage, OutboxStatus};

/// Repository over any [`DatabaseBackend`], implementing the outbox storage contract.
///
/// This is the single implementation that used to be duplicated per dialect in
/// `outbox/{postgres,mysql,sqlite}.rs`. It is also what the concrete backends
/// delegate to, so wrapping a backend in this type directly is equivalent.
#[derive(Debug, Clone)]
pub struct SqlOutboxRepository<B: DatabaseBackend> {
    backend: B,
}

impl<B: DatabaseBackend> SqlOutboxRepository<B> {
    /// Wraps `backend` in an outbox repository.
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    /// Returns the wrapped backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }
}

/// The per-dialect SQL used by [`SqlOutboxRepository`].
///
/// Every entry points at the same asset the former per-dialect modules used;
/// PostgreSQL's `claim_lease` is the batched `VALUES` template rendered by
/// [`render_claim_lease_batch`].
#[derive(Clone, Copy)]
struct OutboxSql {
    insert: &'static str,
    fetch_pending: &'static str,
    claim: &'static str,
    claim_lease: &'static str,
    select_lease_expires_at: Option<&'static str>,
    renew_lease: &'static str,
    mark_published: &'static str,
    select_retry_count: &'static str,
    mark_failed: &'static str,
    recover: &'static str,
    pending_count: &'static str,
    published_count: &'static str,
    failed_count: &'static str,
    fetch_failed: &'static str,
    reprocess_failed: &'static str,
    purge_published: &'static str,
}

const PG_OUTBOX_CLAIM_LEASE_BATCH: &str =
    include_str!("../../../sql/postgres/outbox_claim_lease_batch.sql");

/// Marker replaced by [`render_claim_lease_batch`].
const VALUES_MARKER: &str = "/*VALUES*/";

/// Expands the batched lease-claim `VALUES` list for `count` claimed messages.
///
/// `$1` is the lease duration, so message pairs start at `$2`.
fn render_claim_lease_batch(template: &str, count: usize) -> String {
    let values = (0..count)
        .map(|index| format!("(${}, ${})", 2 + index * 2, 3 + index * 2))
        .collect::<Vec<_>>()
        .join(", ");
    template.replace(VALUES_MARKER, &values)
}

impl OutboxSql {
    fn for_dialect(dialect: SqlDialect) -> Self {
        match dialect {
            SqlDialect::Postgres => Self {
                insert: crate::sql::PG_OUTBOX_INSERT,
                fetch_pending: crate::sql::PG_OUTBOX_FETCH_PENDING,
                claim: crate::sql::PG_OUTBOX_CLAIM,
                claim_lease: PG_OUTBOX_CLAIM_LEASE_BATCH,
                select_lease_expires_at: None,
                renew_lease: crate::sql::PG_OUTBOX_RENEW_LEASE,
                mark_published: crate::sql::PG_OUTBOX_MARK_PUBLISHED,
                select_retry_count: crate::sql::PG_OUTBOX_SELECT_RETRY_COUNT,
                mark_failed: crate::sql::PG_OUTBOX_MARK_FAILED,
                recover: crate::sql::PG_OUTBOX_RECOVER,
                pending_count: crate::sql::PG_OUTBOX_PENDING_COUNT,
                published_count: crate::sql::PG_OUTBOX_PUBLISHED_COUNT,
                failed_count: crate::sql::PG_OUTBOX_FAILED_COUNT,
                fetch_failed: crate::sql::PG_OUTBOX_FETCH_FAILED,
                reprocess_failed: crate::sql::PG_OUTBOX_REPROCESS_FAILED,
                purge_published: crate::sql::PG_OUTBOX_PURGE_PUBLISHED,
            },
            SqlDialect::MySql => Self {
                insert: crate::sql::MYSQL_OUTBOX_INSERT,
                fetch_pending: crate::sql::MYSQL_OUTBOX_FETCH_PENDING,
                claim: crate::sql::MYSQL_OUTBOX_CLAIM,
                claim_lease: crate::sql::MYSQL_OUTBOX_CLAIM_LEASE,
                select_lease_expires_at: Some(crate::sql::MYSQL_OUTBOX_SELECT_LEASE_EXPIRES_AT),
                renew_lease: crate::sql::MYSQL_OUTBOX_RENEW_LEASE,
                mark_published: crate::sql::MYSQL_OUTBOX_MARK_PUBLISHED,
                select_retry_count: crate::sql::MYSQL_OUTBOX_SELECT_RETRY_COUNT,
                mark_failed: crate::sql::MYSQL_OUTBOX_MARK_FAILED,
                recover: crate::sql::MYSQL_OUTBOX_RECOVER,
                pending_count: crate::sql::MYSQL_OUTBOX_PENDING_COUNT,
                published_count: crate::sql::MYSQL_OUTBOX_PUBLISHED_COUNT,
                failed_count: crate::sql::MYSQL_OUTBOX_FAILED_COUNT,
                fetch_failed: crate::sql::MYSQL_OUTBOX_FETCH_FAILED,
                reprocess_failed: crate::sql::MYSQL_OUTBOX_REPROCESS_FAILED,
                purge_published: crate::sql::MYSQL_OUTBOX_PURGE_PUBLISHED,
            },
            SqlDialect::Sqlite => Self {
                insert: crate::sql::SQLITE_OUTBOX_INSERT,
                // Why: SQLite's historical `fetch_pending` intentionally reuses the
                // claim statement (plain `SELECT`, no `FOR UPDATE`), unlike PG/MySQL
                // which have a dedicated non-locking fetch asset.
                fetch_pending: crate::sql::SQLITE_OUTBOX_CLAIM,
                claim: crate::sql::SQLITE_OUTBOX_CLAIM,
                claim_lease: crate::sql::SQLITE_OUTBOX_CLAIM_LEASE,
                select_lease_expires_at: None,
                renew_lease: crate::sql::SQLITE_OUTBOX_RENEW_LEASE,
                mark_published: crate::sql::SQLITE_OUTBOX_MARK_PUBLISHED,
                select_retry_count: crate::sql::SQLITE_OUTBOX_SELECT_RETRY_COUNT,
                mark_failed: crate::sql::SQLITE_OUTBOX_MARK_FAILED,
                recover: crate::sql::SQLITE_OUTBOX_RECOVER,
                pending_count: crate::sql::SQLITE_OUTBOX_PENDING_COUNT,
                published_count: crate::sql::SQLITE_OUTBOX_PUBLISHED_COUNT,
                failed_count: crate::sql::SQLITE_OUTBOX_FAILED_COUNT,
                fetch_failed: crate::sql::SQLITE_OUTBOX_FETCH_FAILED,
                reprocess_failed: crate::sql::SQLITE_OUTBOX_REPROCESS_FAILED,
                purge_published: crate::sql::SQLITE_OUTBOX_PURGE_PUBLISHED,
            },
        }
    }
}

fn repo_err(error: impl std::fmt::Display) -> crate::outbox::error::OutboxError {
    crate::outbox::error::OutboxError::Repository(error.to_string())
}

fn status_str(status: OutboxStatus) -> &'static str {
    match status {
        OutboxStatus::Pending => "pending",
        OutboxStatus::InFlight => "inflight",
        OutboxStatus::Published => "published",
        OutboxStatus::Failed => "failed",
    }
}

/// Encodes a timestamp the way each former dialect module bound it.
///
/// PostgreSQL and SQLite bound `u64` timestamps as `i64`; MySQL bound them as
/// `u64` so `BIGINT UNSIGNED` columns keep their full range.
fn timestamp_param(dialect: SqlDialect, value: u64) -> DbValue {
    match dialect {
        SqlDialect::MySql => DbValue::from(value),
        SqlDialect::Postgres | SqlDialect::Sqlite => DbValue::from(value as i64),
    }
}

fn optional_timestamp_param(dialect: SqlDialect, value: Option<u64>) -> DbValue {
    match dialect {
        SqlDialect::MySql => DbValue::from(value),
        SqlDialect::Postgres | SqlDialect::Sqlite => DbValue::from(value.map(|v| v as i64)),
    }
}

fn outbox_insert_params(dialect: SqlDialect, msg: &OutboxMessage) -> Vec<DbValue> {
    vec![
        DbValue::from(&msg.id),
        DbValue::from(&msg.event_type),
        DbValue::from(msg.payload.as_slice()),
        DbValue::from(status_str(msg.status)),
        DbValue::from(msg.retry_count as i32),
        timestamp_param(dialect, msg.created_at),
        DbValue::from(&msg.last_error),
        optional_timestamp_param(dialect, msg.next_retry_at),
        DbValue::from(&msg.lease_token),
        optional_timestamp_param(dialect, msg.lease_expires_at),
        DbValue::from(&msg.trace_context),
    ]
}

fn optional_column<T: FromDbValue>(row: &DbRow, column: &str) -> Option<T> {
    match row.get_opt(column) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(column, error = %error, "optional outbox column could not be decoded");
            None
        }
    }
}

fn parse_outbox_row(
    row: &DbRow,
    dialect: SqlDialect,
) -> Result<OutboxMessage, crate::outbox::error::OutboxError> {
    let id: String = row.get("id").map_err(repo_err)?;
    let event_type: String = row.get("event_type").map_err(repo_err)?;
    let payload: Vec<u8> = row.get("payload").map_err(repo_err)?;
    let status_str: String = row.get("status").map_err(repo_err)?;
    let status = match status_str.as_str() {
        "pending" => OutboxStatus::Pending,
        "inflight" | "in_flight" => OutboxStatus::InFlight,
        "published" => OutboxStatus::Published,
        "failed" => OutboxStatus::Failed,
        _ => OutboxStatus::Pending,
    };
    let retry_count: i32 = row.get("retry_count").unwrap_or(0);
    let last_error: Option<String> = optional_column(row, "last_error");
    // Why: PostgreSQL and SQLite historically decoded these BIGINT columns as
    // `i64` and cast to `u64`, while MySQL decoded them straight as `u64`
    // (`BIGINT UNSIGNED`). Keep that per-dialect decoding identical.
    let (created_at, next_retry_at, lease_expires_at): (u64, Option<u64>, Option<u64>) =
        match dialect {
            SqlDialect::MySql => (
                row.get("created_at").map_err(repo_err)?,
                optional_column(row, "next_retry_at"),
                optional_column(row, "lease_expires_at"),
            ),
            SqlDialect::Postgres | SqlDialect::Sqlite => (
                row.get::<i64>("created_at")
                    .map(|v| v as u64)
                    .map_err(repo_err)?,
                optional_column::<i64>(row, "next_retry_at").map(|v| v as u64),
                optional_column::<i64>(row, "lease_expires_at").map(|v| v as u64),
            ),
        };
    let lease_token: Option<String> = optional_column(row, "lease_token");
    let trace_context: Option<String> = optional_column(row, "trace_context");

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
