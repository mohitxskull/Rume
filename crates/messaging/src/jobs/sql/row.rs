//! [`DbRow`] decoding shared by every SQL job queue operation.

use std::time::Duration;

use rume_data::persistence::{DbRow, FromDbValue};
use rume_foundation::time::monotonic_now;

use crate::jobs::error::JobError;
use crate::jobs::job::QueuedJob;
use crate::jobs::retry::RetryPolicy;

fn current_epoch_millis() -> i64 {
    rume_foundation::time::now().timestamp_millis()
}

/// Per-call differences between the former dialect row parsers.
#[derive(Default)]
pub(super) struct RowOverrides {
    /// MySQL increments `attempt` in the claim update, so it overrides the
    /// value returned by the locking `SELECT`.
    pub(super) attempt: Option<u32>,
    /// MySQL fills in the worker that just claimed the row.
    pub(super) assigned_worker: Option<String>,
    /// MySQL fills in the lease token generated for the claim.
    pub(super) lease_token: Option<String>,
    /// PostgreSQL falls back to decoding `trace_context` by name when the
    /// positional column cannot be decoded.
    pub(super) trace_fallback: bool,
    /// PostgreSQL's dead-letter listing historically reported `monotonic_now()`
    /// instead of reconstructing the row's `available_at`.
    pub(super) available_at_now: bool,
}

fn required<T: FromDbValue>(row: &DbRow, index: usize) -> Result<T, JobError> {
    row.get_by_index(index)
        .map_err(|e| JobError::Fatal(e.to_string()))
}

/// Decodes an optional column by index, returning `None` on NULL or error.
pub(super) fn optional_at<T: FromDbValue>(row: &DbRow, index: usize) -> Option<T> {
    match row.get_by_index::<Option<T>>(index) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(column = index, error = %error, "optional job column could not be decoded");
            None
        }
    }
}

fn optional_column<T: FromDbValue>(row: &DbRow, column: &str) -> Option<T> {
    match row.get_opt(column) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(column, error = %error, "optional job column could not be decoded");
            None
        }
    }
}

/// Projects the 17-column job row shape into a [`QueuedJob`].
///
/// Column order: id, name, payload, attempt, max_attempts, initial_backoff_ms,
/// max_backoff_ms, backoff_factor, timeout_ms, idempotency_key, tenant_id,
/// assigned_worker, available_at, lease_token, trace_context, queue, priority.
pub(super) fn parse_queued_row(
    row: &DbRow,
    lease_duration: Duration,
    overrides: RowOverrides,
) -> Result<QueuedJob, JobError> {
    let id: String = required(row, 0)?;
    let name: String = required(row, 1)?;
    let payload: Vec<u8> = required(row, 2)?;
    let attempt: i32 = row.get_by_index(3).unwrap_or(0);
    let max_attempts: i32 = row.get_by_index(4).unwrap_or(3);
    let initial_backoff_ms: i64 = row.get_by_index(5).unwrap_or(1000);
    let max_backoff_ms: i64 = row.get_by_index(6).unwrap_or(60000);
    let backoff_factor: f64 = row.get_by_index(7).unwrap_or(2.0);
    let timeout_ms: Option<i64> = optional_at(row, 8);
    let idempotency_key: Option<String> = optional_at(row, 9);
    let tenant_id: Option<String> = optional_at(row, 10);
    let assigned_worker: Option<String> =
        overrides.assigned_worker.or_else(|| optional_at(row, 11));
    let available_at_ms: i64 = row.get_by_index(12).unwrap_or(0);
    let lease_token: Option<String> = overrides.lease_token.or_else(|| optional_at(row, 13));
    let trace_context: Option<String> = match optional_at::<String>(row, 14) {
        Some(trace) => Some(trace),
        None if overrides.trace_fallback => optional_column(row, "trace_context"),
        None => None,
    };
    let queue: String = row
        .get_by_index(15)
        .unwrap_or_else(|_| "default".to_string());
    let priority: i32 = row.get_by_index(16).unwrap_or(0);

    let retry_policy = RetryPolicy {
        max_attempts: max_attempts.max(1) as u32,
        initial_backoff_ms: initial_backoff_ms.max(0) as u64,
        max_backoff_ms: max_backoff_ms.max(0) as u64,
        backoff_factor,
    };
    let timeout = timeout_ms.map(|ms| Duration::from_millis(ms.max(0) as u64));

    let now = current_epoch_millis();
    let available_at = if overrides.available_at_now || available_at_ms <= now {
        monotonic_now()
    } else {
        monotonic_now() + Duration::from_millis((available_at_ms - now).max(0) as u64)
    };

    Ok(QueuedJob {
        id,
        name,
        queue,
        priority,
        payload,
        attempt: overrides.attempt.unwrap_or_else(|| attempt.max(1) as u32),
        retry_policy,
        timeout,
        idempotency_key,
        tenant_id,
        assigned_worker,
        lease_token: lease_token.map(rume_data::coordination::LeaseToken::mint),
        available_at,
        lease_duration,
        trace_context,
    })
}
