//! Per-dialect SQL selection for [`SqlJobQueue`](super::SqlJobQueue).
//!
//! Every statement is the same asset (or the same text) the former
//! `jobs/{postgres,mysql,sqlite}.rs` modules executed. The only rewrites are the
//! `IN (...)` lists: `DbValue` cannot bind SQL arrays, so the PostgreSQL assets
//! expand `= ANY($N)` into an explicit `IN ($N, ...)` list, and the MySQL/SQLite
//! templates expand their `?`/`?N` lists exactly as the inline SQL did.

use rume_foundation::sql::SqlDialect;

/// Marker replaced by [`render_in_list`].
const IN_MARKER: &str = "/*IN*/";

const PG_DEQUEUE_IN_QUEUES: &str = include_str!("../../../sql/postgres/jobs_dequeue_in_queues.sql");
const PG_DEQUEUE_EXCLUDING_QUEUES: &str =
    include_str!("../../../sql/postgres/jobs_dequeue_excluding_queues.sql");
const PG_REAP: &str = include_str!("../../../sql/postgres/jobs_reap.sql");
const PG_HAS_IN_FLIGHT_FOR_WORKERS: &str =
    include_str!("../../../sql/postgres/jobs_has_in_flight_for_workers.sql");

const MYSQL_DEQUEUE_IN_QUEUES: &str = include_str!("../../../sql/mysql/jobs_dequeue_in_queues.sql");
const MYSQL_DEQUEUE_EXCLUDING_QUEUES: &str =
    include_str!("../../../sql/mysql/jobs_dequeue_excluding_queues.sql");

const SQLITE_DEQUEUE_IN_QUEUES: &str =
    include_str!("../../../sql/sqlite/jobs_dequeue_in_queues.sql");
const SQLITE_DEQUEUE_EXCLUDING_QUEUES: &str =
    include_str!("../../../sql/sqlite/jobs_dequeue_excluding_queues.sql");

/// The SQL a [`SqlJobQueue`](super::SqlJobQueue) needs for one dialect.
pub(super) struct JobSql {
    pub(super) schema: &'static str,
    pub(super) insert: &'static str,
    pub(super) claim: &'static str,
    pub(super) claim_update: Option<&'static str>,
    pub(super) dequeue_in: &'static str,
    pub(super) dequeue_excluding: &'static str,
    pub(super) reap: &'static str,
    pub(super) has_in_flight: Option<&'static str>,
    pub(super) ack: &'static str,
    pub(super) nack: &'static str,
    pub(super) defer: &'static str,
    pub(super) dead_letter: &'static str,
    pub(super) renew_lease: &'static str,
    pub(super) pending_count: &'static str,
    pub(super) dead_letter_count: &'static str,
    pub(super) list_dead_letters: &'static str,
    pub(super) replay_dead_letter: &'static str,
    pub(super) purge: &'static str,
    pub(super) purge_indexes: &'static str,
    pub(super) idempotency_check: &'static str,
}

impl JobSql {
    pub(super) fn for_dialect(dialect: SqlDialect) -> Self {
        match dialect {
            SqlDialect::Postgres => Self {
                schema: crate::sql::PG_JOBS_SCHEMA,
                insert: crate::sql::PG_JOBS_INSERT,
                claim: crate::sql::PG_JOBS_CLAIM,
                claim_update: None,
                dequeue_in: PG_DEQUEUE_IN_QUEUES,
                dequeue_excluding: PG_DEQUEUE_EXCLUDING_QUEUES,
                reap: PG_REAP,
                has_in_flight: Some(PG_HAS_IN_FLIGHT_FOR_WORKERS),
                ack: crate::sql::PG_JOBS_ACK,
                nack: crate::sql::PG_JOBS_NACK,
                defer: crate::sql::PG_JOBS_DEFER,
                dead_letter: crate::sql::PG_JOBS_DEAD_LETTER,
                renew_lease: crate::sql::PG_JOBS_RENEW_LEASE,
                pending_count: crate::sql::PG_JOBS_PENDING_COUNT,
                dead_letter_count: crate::sql::PG_JOBS_DEAD_LETTER_COUNT,
                list_dead_letters: crate::sql::PG_JOBS_LIST_DEAD_LETTERS,
                replay_dead_letter: crate::sql::PG_JOBS_REPLAY_DEAD_LETTER,
                purge: crate::sql::PG_JOBS_PURGE,
                purge_indexes: crate::sql::PG_JOBS_PURGE_INDEXES,
                idempotency_check: crate::sql::PG_JOBS_IDEMPOTENCY_CHECK,
            },
            SqlDialect::MySql => Self {
                schema: crate::sql::MYSQL_JOBS_SCHEMA,
                insert: crate::sql::MYSQL_JOBS_INSERT,
                claim: crate::sql::MYSQL_JOBS_CLAIM,
                claim_update: Some(crate::sql::MYSQL_JOBS_CLAIM_UPDATE),
                dequeue_in: MYSQL_DEQUEUE_IN_QUEUES,
                dequeue_excluding: MYSQL_DEQUEUE_EXCLUDING_QUEUES,
                reap: crate::sql::MYSQL_JOBS_REAP,
                has_in_flight: None,
                ack: crate::sql::MYSQL_JOBS_ACK,
                nack: crate::sql::MYSQL_JOBS_NACK,
                defer: crate::sql::MYSQL_JOBS_DEFER,
                dead_letter: crate::sql::MYSQL_JOBS_DEAD_LETTER,
                renew_lease: crate::sql::MYSQL_JOBS_RENEW_LEASE,
                pending_count: crate::sql::MYSQL_JOBS_PENDING_COUNT,
                dead_letter_count: crate::sql::MYSQL_JOBS_DEAD_LETTER_COUNT,
                list_dead_letters: crate::sql::MYSQL_JOBS_LIST_DEAD_LETTERS,
                replay_dead_letter: crate::sql::MYSQL_JOBS_REPLAY_DEAD_LETTER,
                purge: crate::sql::MYSQL_JOBS_PURGE,
                purge_indexes: crate::sql::MYSQL_JOBS_PURGE_INDEXES,
                idempotency_check: crate::sql::MYSQL_JOBS_IDEMPOTENCY_CHECK,
            },
            SqlDialect::Sqlite => Self {
                schema: crate::sql::SQLITE_JOBS_SCHEMA,
                insert: crate::sql::SQLITE_JOBS_INSERT,
                claim: crate::sql::SQLITE_JOBS_CLAIM,
                claim_update: None,
                dequeue_in: SQLITE_DEQUEUE_IN_QUEUES,
                dequeue_excluding: SQLITE_DEQUEUE_EXCLUDING_QUEUES,
                reap: crate::sql::SQLITE_JOBS_REAP,
                has_in_flight: None,
                ack: crate::sql::SQLITE_JOBS_ACK,
                nack: crate::sql::SQLITE_JOBS_NACK,
                defer: crate::sql::SQLITE_JOBS_DEFER,
                dead_letter: crate::sql::SQLITE_JOBS_DEAD_LETTER,
                renew_lease: crate::sql::SQLITE_JOBS_RENEW_LEASE,
                pending_count: crate::sql::SQLITE_JOBS_PENDING_COUNT,
                dead_letter_count: crate::sql::SQLITE_JOBS_DEAD_LETTER_COUNT,
                list_dead_letters: crate::sql::SQLITE_JOBS_LIST_DEAD_LETTERS,
                replay_dead_letter: crate::sql::SQLITE_JOBS_REPLAY_DEAD_LETTER,
                purge: crate::sql::SQLITE_JOBS_PURGE,
                purge_indexes: crate::sql::SQLITE_JOBS_PURGE_INDEXES,
                idempotency_check: crate::sql::SQLITE_JOBS_IDEMPOTENCY_CHECK,
            },
        }
    }
}

/// Expands `count` placeholders starting at the 1-based `start` index.
///
/// PostgreSQL uses numbered `$N` placeholders, SQLite numbered `?N`, and MySQL
/// plain `?`.
pub(super) fn expand_in_list(dialect: SqlDialect, start: usize, count: usize) -> String {
    (0..count)
        .map(|offset| match dialect {
            SqlDialect::Postgres => format!("${}", start + offset),
            SqlDialect::Sqlite => format!("?{}", start + offset),
            SqlDialect::MySql => "?".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Renders an `IN (...)` template for `count` bound values.
pub(super) fn render_in_list(
    template: &str,
    dialect: SqlDialect,
    start: usize,
    count: usize,
) -> String {
    template.replace(IN_MARKER, &expand_in_list(dialect, start, count))
}
