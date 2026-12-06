//! SQL statements owned by `rume-messaging`.
//!
//! Assets live in `crates/messaging/sql/<dialect>/`. Statements that
//! `rume-data` still executes (or that a `rume-data` caller shares) are
//! re-exported here so callers have a single SQL path per crate.

pub use rume_data::sql::{
    MYSQL_OUTBOX_SCHEMA, PG_JOBS_SCHEMA, PG_OUTBOX_SCHEMA, SQLITE_OUTBOX_SCHEMA,
};

/// Claim the next batch of pending jobs.
pub const PG_JOBS_CLAIM: &str = include_str!("../sql/postgres/jobs_claim.sql");

/// Insert a new durable job.
pub const PG_JOBS_INSERT: &str = include_str!("../sql/postgres/jobs_insert.sql");

/// Count currently pending jobs.
pub const PG_JOBS_PENDING_COUNT: &str = include_str!("../sql/postgres/jobs_pending_count.sql");

/// Count jobs in the dead-letter queue.
pub const PG_JOBS_DEAD_LETTER_COUNT: &str =
    include_str!("../sql/postgres/jobs_dead_letter_count.sql");

/// Check for an existing idempotency key.
pub const PG_JOBS_IDEMPOTENCY_CHECK: &str =
    include_str!("../sql/postgres/jobs_idempotency_check.sql");

/// Acknowledge a claimed job.
pub const PG_JOBS_ACK: &str = include_str!("../sql/postgres/jobs_ack.sql");

/// Negatively acknowledge a claimed job.
pub const PG_JOBS_NACK: &str = include_str!("../sql/postgres/jobs_nack.sql");

/// Defer a job until a later time.
pub const PG_JOBS_DEFER: &str = include_str!("../sql/postgres/jobs_defer.sql");

/// Move a job to the dead-letter queue.
pub const PG_JOBS_DEAD_LETTER: &str = include_str!("../sql/postgres/jobs_dead_letter.sql");

/// Renew the lease of an in-flight job.
pub const PG_JOBS_RENEW_LEASE: &str = include_str!("../sql/postgres/jobs_renew_lease.sql");

/// List dead-lettered jobs.
pub const PG_JOBS_LIST_DEAD_LETTERS: &str =
    include_str!("../sql/postgres/jobs_list_dead_letters.sql");

/// Replay a dead-lettered job.
pub const PG_JOBS_REPLAY_DEAD_LETTER: &str =
    include_str!("../sql/postgres/jobs_replay_dead_letter.sql");

/// Purge terminal jobs.
pub const PG_JOBS_PURGE: &str = include_str!("../sql/postgres/jobs_purge.sql");
/// Additive jobs migration: drops soft-deleted rows and adds purge/in-flight indexes.
pub const PG_JOBS_PURGE_INDEXES: &str = include_str!("../sql/postgres/jobs_purge_indexes.sql");

/// Claim pending outbox messages.
pub const MYSQL_OUTBOX_CLAIM: &str = include_str!("../sql/mysql/outbox_claim.sql");

/// Fetch pending messages without claiming them.
pub const MYSQL_OUTBOX_FETCH_PENDING: &str = include_str!("../sql/mysql/outbox_fetch_pending.sql");

/// Insert a new outbox message.
pub const MYSQL_OUTBOX_INSERT: &str = include_str!("../sql/mysql/outbox_insert.sql");

/// Recover outbox messages with expired leases.
pub const MYSQL_OUTBOX_RECOVER: &str = include_str!("../sql/mysql/outbox_recover.sql");

/// Claim pending messages with an explicit lease.
pub const MYSQL_OUTBOX_CLAIM_LEASE: &str = include_str!("../sql/mysql/outbox_claim_lease.sql");

/// Select the lease expiry of a claimed message.
pub const MYSQL_OUTBOX_SELECT_LEASE_EXPIRES_AT: &str =
    include_str!("../sql/mysql/outbox_select_lease_expires_at.sql");

/// Renew the lease of a claimed message.
pub const MYSQL_OUTBOX_RENEW_LEASE: &str = include_str!("../sql/mysql/outbox_renew_lease.sql");

/// Mark a message as published.
pub const MYSQL_OUTBOX_MARK_PUBLISHED: &str =
    include_str!("../sql/mysql/outbox_mark_published.sql");

/// Select the retry count of a message.
pub const MYSQL_OUTBOX_SELECT_RETRY_COUNT: &str =
    include_str!("../sql/mysql/outbox_select_retry_count.sql");

/// Mark a message as failed.
pub const MYSQL_OUTBOX_MARK_FAILED: &str = include_str!("../sql/mysql/outbox_mark_failed.sql");

/// Count pending messages.
pub const MYSQL_OUTBOX_PENDING_COUNT: &str = include_str!("../sql/mysql/outbox_pending_count.sql");

/// Count published messages.
pub const MYSQL_OUTBOX_PUBLISHED_COUNT: &str =
    include_str!("../sql/mysql/outbox_published_count.sql");

/// Count failed messages.
pub const MYSQL_OUTBOX_FAILED_COUNT: &str = include_str!("../sql/mysql/outbox_failed_count.sql");

/// Fetch failed messages.
pub const MYSQL_OUTBOX_FETCH_FAILED: &str = include_str!("../sql/mysql/outbox_fetch_failed.sql");

/// Re-process a failed message.
pub const MYSQL_OUTBOX_REPROCESS_FAILED: &str =
    include_str!("../sql/mysql/outbox_reprocess_failed.sql");

/// Purge published messages.
pub const MYSQL_OUTBOX_PURGE_PUBLISHED: &str =
    include_str!("../sql/mysql/outbox_purge_published.sql");

/// Claim pending outbox messages.
pub const PG_OUTBOX_CLAIM: &str = include_str!("../sql/postgres/outbox_claim.sql");

/// Fetch pending messages without claiming them.
pub const PG_OUTBOX_FETCH_PENDING: &str = include_str!("../sql/postgres/outbox_fetch_pending.sql");

/// Insert a new outbox message.
pub const PG_OUTBOX_INSERT: &str = include_str!("../sql/postgres/outbox_insert.sql");

/// Recover outbox messages with expired leases.
pub const PG_OUTBOX_RECOVER: &str = include_str!("../sql/postgres/outbox_recover.sql");

/// Renew the lease of a claimed message.
pub const PG_OUTBOX_RENEW_LEASE: &str = include_str!("../sql/postgres/outbox_renew_lease.sql");

/// Mark a message as published.
pub const PG_OUTBOX_MARK_PUBLISHED: &str =
    include_str!("../sql/postgres/outbox_mark_published.sql");

/// Select the retry count of a message.
pub const PG_OUTBOX_SELECT_RETRY_COUNT: &str =
    include_str!("../sql/postgres/outbox_select_retry_count.sql");

/// Mark a message as failed.
pub const PG_OUTBOX_MARK_FAILED: &str = include_str!("../sql/postgres/outbox_mark_failed.sql");

/// Count pending messages.
pub const PG_OUTBOX_PENDING_COUNT: &str = include_str!("../sql/postgres/outbox_pending_count.sql");

/// Count published messages.
pub const PG_OUTBOX_PUBLISHED_COUNT: &str =
    include_str!("../sql/postgres/outbox_published_count.sql");

/// Count failed messages.
pub const PG_OUTBOX_FAILED_COUNT: &str = include_str!("../sql/postgres/outbox_failed_count.sql");

/// Fetch failed messages.
pub const PG_OUTBOX_FETCH_FAILED: &str = include_str!("../sql/postgres/outbox_fetch_failed.sql");

/// Re-process a failed message.
pub const PG_OUTBOX_REPROCESS_FAILED: &str =
    include_str!("../sql/postgres/outbox_reprocess_failed.sql");

/// Purge published messages.
pub const PG_OUTBOX_PURGE_PUBLISHED: &str =
    include_str!("../sql/postgres/outbox_purge_published.sql");

/// Claim pending outbox messages.
pub const SQLITE_OUTBOX_CLAIM: &str = include_str!("../sql/sqlite/outbox_claim.sql");

/// Insert a new outbox message.
pub const SQLITE_OUTBOX_INSERT: &str = include_str!("../sql/sqlite/outbox_insert.sql");

/// Recover outbox messages with expired leases.
pub const SQLITE_OUTBOX_RECOVER: &str = include_str!("../sql/sqlite/outbox_recover.sql");

/// Claim pending messages with an explicit lease.
pub const SQLITE_OUTBOX_CLAIM_LEASE: &str = include_str!("../sql/sqlite/outbox_claim_lease.sql");

/// Renew the lease of a claimed message.
pub const SQLITE_OUTBOX_RENEW_LEASE: &str = include_str!("../sql/sqlite/outbox_renew_lease.sql");

/// Mark a message as published.
pub const SQLITE_OUTBOX_MARK_PUBLISHED: &str =
    include_str!("../sql/sqlite/outbox_mark_published.sql");

/// Select the retry count of a message.
pub const SQLITE_OUTBOX_SELECT_RETRY_COUNT: &str =
    include_str!("../sql/sqlite/outbox_select_retry_count.sql");

/// Mark a message as failed.
pub const SQLITE_OUTBOX_MARK_FAILED: &str = include_str!("../sql/sqlite/outbox_mark_failed.sql");

/// Count pending messages.
pub const SQLITE_OUTBOX_PENDING_COUNT: &str =
    include_str!("../sql/sqlite/outbox_pending_count.sql");

/// Count published messages.
pub const SQLITE_OUTBOX_PUBLISHED_COUNT: &str =
    include_str!("../sql/sqlite/outbox_published_count.sql");

/// Count failed messages.
pub const SQLITE_OUTBOX_FAILED_COUNT: &str = include_str!("../sql/sqlite/outbox_failed_count.sql");

/// Fetch failed messages.
pub const SQLITE_OUTBOX_FETCH_FAILED: &str = include_str!("../sql/sqlite/outbox_fetch_failed.sql");

/// Re-process a failed message.
pub const SQLITE_OUTBOX_REPROCESS_FAILED: &str =
    include_str!("../sql/sqlite/outbox_reprocess_failed.sql");

/// Purge published messages.
pub const SQLITE_OUTBOX_PURGE_PUBLISHED: &str =
    include_str!("../sql/sqlite/outbox_purge_published.sql");

/// Schema DDL for the durable `rume_jobs` table in SQLite.
pub const SQLITE_JOBS_SCHEMA: &str = include_str!("../sql/sqlite/jobs_schema.sql");

/// Insert a new durable job in SQLite.
pub const SQLITE_JOBS_INSERT: &str = include_str!("../sql/sqlite/jobs_insert.sql");

/// Claim the next available pending job in SQLite.
pub const SQLITE_JOBS_CLAIM: &str = include_str!("../sql/sqlite/jobs_claim.sql");

/// Acknowledge a claimed job in SQLite.
pub const SQLITE_JOBS_ACK: &str = include_str!("../sql/sqlite/jobs_ack.sql");

/// Negatively acknowledge a claimed job in SQLite.
pub const SQLITE_JOBS_NACK: &str = include_str!("../sql/sqlite/jobs_nack.sql");

/// Defer a job until a later time in SQLite.
pub const SQLITE_JOBS_DEFER: &str = include_str!("../sql/sqlite/jobs_defer.sql");

/// Move a job to the dead-letter queue in SQLite.
pub const SQLITE_JOBS_DEAD_LETTER: &str = include_str!("../sql/sqlite/jobs_dead_letter.sql");

/// Renew the lease of an in-flight job in SQLite.
pub const SQLITE_JOBS_RENEW_LEASE: &str = include_str!("../sql/sqlite/jobs_renew_lease.sql");

/// Reap jobs abandoned by a dead worker in SQLite.
pub const SQLITE_JOBS_REAP: &str = include_str!("../sql/sqlite/jobs_reap.sql");

/// Count currently pending jobs in SQLite.
pub const SQLITE_JOBS_PENDING_COUNT: &str = include_str!("../sql/sqlite/jobs_pending_count.sql");

/// Count jobs in the dead-letter queue in SQLite.
pub const SQLITE_JOBS_DEAD_LETTER_COUNT: &str =
    include_str!("../sql/sqlite/jobs_dead_letter_count.sql");

/// Check for an existing idempotency key in SQLite.
pub const SQLITE_JOBS_IDEMPOTENCY_CHECK: &str =
    include_str!("../sql/sqlite/jobs_idempotency_check.sql");

/// List dead-lettered jobs in SQLite.
pub const SQLITE_JOBS_LIST_DEAD_LETTERS: &str =
    include_str!("../sql/sqlite/jobs_list_dead_letters.sql");

/// Replay a dead-lettered job in SQLite.
pub const SQLITE_JOBS_REPLAY_DEAD_LETTER: &str =
    include_str!("../sql/sqlite/jobs_replay_dead_letter.sql");

/// Purge terminal jobs in SQLite.
pub const SQLITE_JOBS_PURGE: &str = include_str!("../sql/sqlite/jobs_purge.sql");
/// Additive jobs migration: drops soft-deleted rows and adds purge/in-flight indexes.
pub const SQLITE_JOBS_PURGE_INDEXES: &str = include_str!("../sql/sqlite/jobs_purge_indexes.sql");

/// Schema DDL for the durable `rume_jobs` table in MySQL.
pub const MYSQL_JOBS_SCHEMA: &str = include_str!("../sql/mysql/jobs_schema.sql");

/// Insert a new durable job in MySQL.
pub const MYSQL_JOBS_INSERT: &str = include_str!("../sql/mysql/jobs_insert.sql");

/// Select and lock the next available pending job in MySQL.
pub const MYSQL_JOBS_CLAIM: &str = include_str!("../sql/mysql/jobs_claim.sql");

/// Update a locked job row to `in_flight` in MySQL.
pub const MYSQL_JOBS_CLAIM_UPDATE: &str = include_str!("../sql/mysql/jobs_claim_update.sql");

/// Acknowledge a claimed job in MySQL.
pub const MYSQL_JOBS_ACK: &str = include_str!("../sql/mysql/jobs_ack.sql");

/// Negatively acknowledge a claimed job in MySQL.
pub const MYSQL_JOBS_NACK: &str = include_str!("../sql/mysql/jobs_nack.sql");

/// Defer a job until a later time in MySQL.
pub const MYSQL_JOBS_DEFER: &str = include_str!("../sql/mysql/jobs_defer.sql");

/// Move a job to the dead-letter queue in MySQL.
pub const MYSQL_JOBS_DEAD_LETTER: &str = include_str!("../sql/mysql/jobs_dead_letter.sql");

/// Renew the lease of an in-flight job in MySQL.
pub const MYSQL_JOBS_RENEW_LEASE: &str = include_str!("../sql/mysql/jobs_renew_lease.sql");

/// Reap jobs abandoned by a dead worker in MySQL.
pub const MYSQL_JOBS_REAP: &str = include_str!("../sql/mysql/jobs_reap.sql");

/// Count currently pending jobs in MySQL.
pub const MYSQL_JOBS_PENDING_COUNT: &str = include_str!("../sql/mysql/jobs_pending_count.sql");

/// Count jobs in the dead-letter queue in MySQL.
pub const MYSQL_JOBS_DEAD_LETTER_COUNT: &str =
    include_str!("../sql/mysql/jobs_dead_letter_count.sql");

/// Check for an existing idempotency key in MySQL.
pub const MYSQL_JOBS_IDEMPOTENCY_CHECK: &str =
    include_str!("../sql/mysql/jobs_idempotency_check.sql");

/// List dead-lettered jobs in MySQL.
pub const MYSQL_JOBS_LIST_DEAD_LETTERS: &str =
    include_str!("../sql/mysql/jobs_list_dead_letters.sql");

/// Replay a dead-lettered job in MySQL.
pub const MYSQL_JOBS_REPLAY_DEAD_LETTER: &str =
    include_str!("../sql/mysql/jobs_replay_dead_letter.sql");

/// Purge terminal jobs in MySQL.
pub const MYSQL_JOBS_PURGE: &str = include_str!("../sql/mysql/jobs_purge.sql");
/// Additive jobs migration: drops soft-deleted rows and adds purge/in-flight indexes.
pub const MYSQL_JOBS_PURGE_INDEXES: &str = include_str!("../sql/mysql/jobs_purge_indexes.sql");

/// Schema DDL for `rume_job_batches` in SQLite.
pub const SQLITE_BATCHES_SCHEMA: &str = include_str!("../sql/sqlite/batches_schema.sql");

/// Insert a new job batch in SQLite.
pub const SQLITE_BATCHES_INSERT: &str = include_str!("../sql/sqlite/batches_insert.sql");

/// Load a job batch by ID in SQLite.
pub const SQLITE_BATCHES_LOAD: &str = include_str!("../sql/sqlite/batches_load.sql");

/// Record a completed job in a batch in SQLite.
pub const SQLITE_BATCHES_RECORD_SUCCESS: &str =
    include_str!("../sql/sqlite/batches_record_success.sql");

/// Record a failed job in a batch in SQLite.
pub const SQLITE_BATCHES_RECORD_FAILURE: &str =
    include_str!("../sql/sqlite/batches_record_failure.sql");

/// Record an idempotent per-job outcome in SQLite.
pub const SQLITE_BATCHES_RECORD_JOB_OUTCOME: &str =
    include_str!("../sql/sqlite/batches_record_job_outcome.sql");

/// Claim the `then` callback dispatch lock in SQLite.
pub const SQLITE_BATCHES_CLAIM_THEN: &str = include_str!("../sql/sqlite/batches_claim_then.sql");

/// Release the `then` callback dispatch lock in SQLite.
pub const SQLITE_BATCHES_RELEASE_THEN: &str =
    include_str!("../sql/sqlite/batches_release_then.sql");

/// Claim the `finally` callback dispatch lock in SQLite.
pub const SQLITE_BATCHES_CLAIM_FINALLY: &str =
    include_str!("../sql/sqlite/batches_claim_finally.sql");

/// Release the `finally` callback dispatch lock in SQLite.
pub const SQLITE_BATCHES_RELEASE_FINALLY: &str =
    include_str!("../sql/sqlite/batches_release_finally.sql");

/// Cancel a running batch in SQLite.
pub const SQLITE_BATCHES_CANCEL: &str = include_str!("../sql/sqlite/batches_cancel.sql");

/// Schema DDL for `rume_job_batches` in PostgreSQL.
pub const PG_BATCHES_SCHEMA: &str = include_str!("../sql/postgres/batches_schema.sql");

/// Insert a new job batch in PostgreSQL.
pub const PG_BATCHES_INSERT: &str = include_str!("../sql/postgres/batches_insert.sql");

/// Load a job batch by ID in PostgreSQL.
pub const PG_BATCHES_LOAD: &str = include_str!("../sql/postgres/batches_load.sql");

/// Record a completed job in a batch in PostgreSQL.
pub const PG_BATCHES_RECORD_SUCCESS: &str =
    include_str!("../sql/postgres/batches_record_success.sql");

/// Record a failed job in a batch in PostgreSQL.
pub const PG_BATCHES_RECORD_FAILURE: &str =
    include_str!("../sql/postgres/batches_record_failure.sql");

/// Record an idempotent per-job outcome in PostgreSQL.
pub const PG_BATCHES_RECORD_JOB_OUTCOME: &str =
    include_str!("../sql/postgres/batches_record_job_outcome.sql");

/// Claim the `then` callback dispatch lock in PostgreSQL.
pub const PG_BATCHES_CLAIM_THEN: &str = include_str!("../sql/postgres/batches_claim_then.sql");

/// Release the `then` callback dispatch lock in PostgreSQL.
pub const PG_BATCHES_RELEASE_THEN: &str = include_str!("../sql/postgres/batches_release_then.sql");

/// Claim the `finally` callback dispatch lock in PostgreSQL.
pub const PG_BATCHES_CLAIM_FINALLY: &str =
    include_str!("../sql/postgres/batches_claim_finally.sql");

/// Release the `finally` callback dispatch lock in PostgreSQL.
pub const PG_BATCHES_RELEASE_FINALLY: &str =
    include_str!("../sql/postgres/batches_release_finally.sql");

/// Cancel a running batch in PostgreSQL.
pub const PG_BATCHES_CANCEL: &str = include_str!("../sql/postgres/batches_cancel.sql");

/// Schema DDL for `rume_job_batches` in MySQL.
pub const MYSQL_BATCHES_SCHEMA: &str = include_str!("../sql/mysql/batches_schema.sql");

/// Insert a new job batch in MySQL.
pub const MYSQL_BATCHES_INSERT: &str = include_str!("../sql/mysql/batches_insert.sql");

/// Load a job batch by ID in MySQL.
pub const MYSQL_BATCHES_LOAD: &str = include_str!("../sql/mysql/batches_load.sql");

/// Record a completed job in a batch in MySQL.
pub const MYSQL_BATCHES_RECORD_SUCCESS: &str =
    include_str!("../sql/mysql/batches_record_success.sql");

/// Record a failed job in a batch in MySQL.
pub const MYSQL_BATCHES_RECORD_FAILURE: &str =
    include_str!("../sql/mysql/batches_record_failure.sql");

/// Record an idempotent per-job outcome in MySQL.
pub const MYSQL_BATCHES_RECORD_JOB_OUTCOME: &str =
    include_str!("../sql/mysql/batches_record_job_outcome.sql");

/// Claim the `then` callback dispatch lock in MySQL.
pub const MYSQL_BATCHES_CLAIM_THEN: &str = include_str!("../sql/mysql/batches_claim_then.sql");

/// Release the `then` callback dispatch lock in MySQL.
pub const MYSQL_BATCHES_RELEASE_THEN: &str = include_str!("../sql/mysql/batches_release_then.sql");

/// Claim the `finally` callback dispatch lock in MySQL.
pub const MYSQL_BATCHES_CLAIM_FINALLY: &str =
    include_str!("../sql/mysql/batches_claim_finally.sql");

/// Release the `finally` callback dispatch lock in MySQL.
pub const MYSQL_BATCHES_RELEASE_FINALLY: &str =
    include_str!("../sql/mysql/batches_release_finally.sql");

/// Cancel a running batch in MySQL.
pub const MYSQL_BATCHES_CANCEL: &str = include_str!("../sql/mysql/batches_cancel.sql");

/// Schema DDL for `rume_webhook_deliveries` in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_SCHEMA: &str =
    include_str!("../sql/sqlite/webhook_deliveries_schema.sql");

/// Schema DDL for `rume_webhook_deliveries` in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_SCHEMA: &str =
    include_str!("../sql/postgres/webhook_deliveries_schema.sql");

/// Schema DDL for `rume_webhook_deliveries` in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_SCHEMA: &str =
    include_str!("../sql/mysql/webhook_deliveries_schema.sql");

/// Additive lease columns and endpoint index for webhook deliveries in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_LEASE_SCHEMA: &str =
    include_str!("../sql/sqlite/webhook_deliveries_lease_schema.sql");

/// Down migration for the webhook delivery lease columns in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_LEASE_DOWN: &str =
    include_str!("../sql/sqlite/webhook_deliveries_lease_down.sql");

/// Additive lease columns and endpoint index for webhook deliveries in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_LEASE_SCHEMA: &str =
    include_str!("../sql/postgres/webhook_deliveries_lease_schema.sql");

/// Down migration for the webhook delivery lease columns in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_LEASE_DOWN: &str =
    include_str!("../sql/postgres/webhook_deliveries_lease_down.sql");

/// Additive lease columns and endpoint index for webhook deliveries in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_LEASE_SCHEMA: &str =
    include_str!("../sql/mysql/webhook_deliveries_lease_schema.sql");

/// Down migration for the webhook delivery lease columns in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_LEASE_DOWN: &str =
    include_str!("../sql/mysql/webhook_deliveries_lease_down.sql");

/// Upsert a webhook delivery record in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_UPSERT: &str =
    include_str!("../sql/sqlite/webhook_deliveries_upsert.sql");

/// Fetch a webhook delivery record by ID in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_GET: &str =
    include_str!("../sql/sqlite/webhook_deliveries_get.sql");

/// List webhook delivery records for an endpoint in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT: &str =
    include_str!("../sql/sqlite/webhook_deliveries_list_by_endpoint.sql");

/// List due pending webhook delivery records in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_LIST_DUE: &str =
    include_str!("../sql/sqlite/webhook_deliveries_list_due.sql");

/// Atomically claim due pending or lease-expired webhook delivery records in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_CLAIM_DUE: &str =
    include_str!("../sql/sqlite/webhook_deliveries_claim_due.sql");

/// Transition a locked webhook delivery record to `in_flight` in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE: &str =
    include_str!("../sql/sqlite/webhook_deliveries_claim_due_update.sql");

/// Dead-letter a poison-pill webhook delivery in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_CLAIM_FAIL: &str =
    include_str!("../sql/sqlite/webhook_deliveries_claim_fail.sql");

/// Conditionally finalize an in-flight webhook delivery record in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_COMPLETE: &str =
    include_str!("../sql/sqlite/webhook_deliveries_complete.sql");

/// Upsert a webhook delivery record in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_UPSERT: &str =
    include_str!("../sql/postgres/webhook_deliveries_upsert.sql");

/// Fetch a webhook delivery record by ID in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_GET: &str =
    include_str!("../sql/postgres/webhook_deliveries_get.sql");

/// List webhook delivery records for an endpoint in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT: &str =
    include_str!("../sql/postgres/webhook_deliveries_list_by_endpoint.sql");

/// List due pending webhook delivery records in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_LIST_DUE: &str =
    include_str!("../sql/postgres/webhook_deliveries_list_due.sql");

/// Atomically claim due pending or lease-expired webhook delivery records in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_CLAIM_DUE: &str =
    include_str!("../sql/postgres/webhook_deliveries_claim_due.sql");

/// Conditionally finalize an in-flight webhook delivery record in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_COMPLETE: &str =
    include_str!("../sql/postgres/webhook_deliveries_complete.sql");

/// Upsert a webhook delivery record in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_UPSERT: &str =
    include_str!("../sql/mysql/webhook_deliveries_upsert.sql");

/// Fetch a webhook delivery record by ID in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_GET: &str =
    include_str!("../sql/mysql/webhook_deliveries_get.sql");

/// List webhook delivery records for an endpoint in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT: &str =
    include_str!("../sql/mysql/webhook_deliveries_list_by_endpoint.sql");

/// List due pending webhook delivery records in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_LIST_DUE: &str =
    include_str!("../sql/mysql/webhook_deliveries_list_due.sql");

/// Select and lock due webhook delivery records in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_CLAIM_DUE_SELECT: &str =
    include_str!("../sql/postgres/webhook_deliveries_claim_due_select.sql");

/// Transition a locked webhook delivery record to `in_flight` in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE: &str =
    include_str!("../sql/postgres/webhook_deliveries_claim_due_update.sql");

/// Dead-letter a poison-pill webhook delivery in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_CLAIM_FAIL: &str =
    include_str!("../sql/postgres/webhook_deliveries_claim_fail.sql");

/// Select and lock due webhook delivery records in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_CLAIM_DUE_SELECT: &str =
    include_str!("../sql/mysql/webhook_deliveries_claim_due_select.sql");

/// Transition a locked webhook delivery record to `in_flight` in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE: &str =
    include_str!("../sql/mysql/webhook_deliveries_claim_due_update.sql");

/// Dead-letter a poison-pill webhook delivery in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_CLAIM_FAIL: &str =
    include_str!("../sql/mysql/webhook_deliveries_claim_fail.sql");

/// Extend a webhook delivery lease in PostgreSQL.
pub const PG_WEBHOOK_DELIVERIES_RENEW_LEASE: &str =
    include_str!("../sql/postgres/webhook_deliveries_renew_lease.sql");

/// Extend a webhook delivery lease in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_RENEW_LEASE: &str =
    include_str!("../sql/mysql/webhook_deliveries_renew_lease.sql");

/// Extend a webhook delivery lease in SQLite.
pub const SQLITE_WEBHOOK_DELIVERIES_RENEW_LEASE: &str =
    include_str!("../sql/sqlite/webhook_deliveries_renew_lease.sql");

/// Conditionally finalize an in-flight webhook delivery record in MySQL.
pub const MYSQL_WEBHOOK_DELIVERIES_COMPLETE: &str =
    include_str!("../sql/mysql/webhook_deliveries_complete.sql");
