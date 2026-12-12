use std::time::Duration;

use rume_data::persistence::{DbRow, DbValue};
use rume_foundation::sql::SqlDialect;

use super::dialect::{JobSql, expand_in_list, render_in_list};
use super::row::{RowOverrides, parse_queued_row};

#[test]
fn in_list_placeholders_follow_each_dialects_numbering() {
    assert_eq!(expand_in_list(SqlDialect::Postgres, 4, 3), "$4, $5, $6");
    assert_eq!(expand_in_list(SqlDialect::Sqlite, 4, 3), "?4, ?5, ?6");
    assert_eq!(expand_in_list(SqlDialect::MySql, 1, 3), "?, ?, ?");
}

#[test]
fn queue_filter_templates_expand_for_every_dialect() {
    let cases = [
        (SqlDialect::Postgres, "IN ($4, $5)"),
        (SqlDialect::Sqlite, "IN (?4, ?5)"),
        (SqlDialect::MySql, "IN (?, ?)"),
    ];
    for (dialect, expected) in cases {
        let sql = JobSql::for_dialect(dialect);
        let included = render_in_list(sql.dequeue_in, dialect, 4, 2);
        assert!(
            included.contains(expected),
            "{dialect:?} dequeue-in must expand {expected:?}, got: {included}"
        );
        assert!(!included.contains("/*IN*/"), "marker must be replaced");
        let excluded = render_in_list(sql.dequeue_excluding, dialect, 4, 2);
        let negated = expected.replacen("IN", "NOT IN", 1);
        assert!(
            excluded.contains(negated.as_str()),
            "{dialect:?} dequeue-excluding must negate the list, got: {excluded}"
        );
    }
}

#[test]
fn postgres_reap_and_in_flight_templates_expand_from_index_one() {
    let sql = JobSql::for_dialect(SqlDialect::Postgres);
    let reap = render_in_list(sql.reap, SqlDialect::Postgres, 1, 2);
    assert!(reap.contains("assigned_worker IN ($1, $2)"));
    let in_flight = render_in_list(
        sql.has_in_flight.expect("postgres in-flight probe"),
        SqlDialect::Postgres,
        1,
        2,
    );
    assert!(in_flight.contains("assigned_worker IN ($1, $2)"));
}

fn sample_row() -> DbRow {
    let columns = [
        "id",
        "name",
        "payload",
        "attempt",
        "max_attempts",
        "initial_backoff_ms",
        "max_backoff_ms",
        "backoff_factor",
        "timeout_ms",
        "idempotency_key",
        "tenant_id",
        "assigned_worker",
        "available_at",
        "lease_token",
        "trace_context",
        "queue",
        "priority",
    ];
    DbRow::new(
        columns.iter().map(|column| column.to_string()).collect(),
        vec![
            DbValue::Text("job-1".into()),
            DbValue::Text("sample_job".into()),
            DbValue::Bytes(vec![1, 2, 3]),
            DbValue::Int(2),
            DbValue::Int(5),
            DbValue::Int(100),
            DbValue::Int(1000),
            DbValue::Float(2.5),
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Text("worker-a".into()),
            DbValue::Int(0),
            DbValue::Text("token-a".into()),
            DbValue::Text("trace-1".into()),
            DbValue::Text("default".into()),
            DbValue::Int(7),
        ],
    )
}

#[test]
fn parses_the_seventeen_column_job_row() {
    let job = parse_queued_row(
        &sample_row(),
        Duration::from_secs(60),
        RowOverrides::default(),
        &rume_foundation::time::SystemClock,
    )
    .expect("row parses");

    assert_eq!(job.id, "job-1");
    assert_eq!(job.name, "sample_job");
    assert_eq!(job.payload, vec![1, 2, 3]);
    assert_eq!(job.attempt, 2);
    assert_eq!(job.retry_policy.max_attempts, 5);
    assert_eq!(job.retry_policy.initial_backoff_ms, 100);
    assert_eq!(job.retry_policy.max_backoff_ms, 1000);
    assert_eq!(job.retry_policy.backoff_factor, 2.5);
    assert_eq!(job.assigned_worker.as_deref(), Some("worker-a"));
    assert_eq!(job.lease_token.as_deref(), Some("token-a"));
    assert_eq!(job.trace_context.as_deref(), Some("trace-1"));
    assert_eq!(job.queue, "default");
    assert_eq!(job.priority, 7);
    assert_eq!(job.lease_duration, Duration::from_secs(60));
}

#[test]
fn claim_overrides_replace_attempt_worker_and_token() {
    let job = parse_queued_row(
        &sample_row(),
        Duration::from_secs(60),
        RowOverrides {
            attempt: Some(3),
            assigned_worker: Some("worker-b".into()),
            lease_token: Some("token-b".into()),
            ..RowOverrides::default()
        },
        &rume_foundation::time::SystemClock,
    )
    .expect("row parses");

    assert_eq!(job.attempt, 3);
    assert_eq!(job.assigned_worker.as_deref(), Some("worker-b"));
    assert_eq!(job.lease_token.as_deref(), Some("token-b"));
}

#[test]
fn jobs_migrations_are_registered_for_every_dialect() {
    use super::{JOBS_MIGRATION_ID, migrations};

    let mut schemas = Vec::new();
    for dialect in [SqlDialect::Postgres, SqlDialect::MySql, SqlDialect::Sqlite] {
        let migrations = migrations(dialect);
        assert_eq!(
            migrations.len(),
            2,
            "{dialect:?} must register the schema and index migrations"
        );
        assert_eq!(migrations[0].id, JOBS_MIGRATION_ID, "{dialect:?}");
        assert_eq!(
            migrations[1].id,
            super::JOBS_PURGE_INDEXES_MIGRATION_ID,
            "{dialect:?}"
        );
        let up_sql = migrations[0].up_sql.as_deref().expect("up sql");
        assert!(!up_sql.trim().is_empty(), "{dialect:?} schema empty");
        let index_sql = migrations[1].up_sql.as_deref().expect("index sql");
        assert!(index_sql.contains("idx_rume_jobs_purge"), "{dialect:?}");
        assert!(index_sql.contains("idx_rume_jobs_in_flight"), "{dialect:?}");
        schemas.push(up_sql.to_string());
    }
    assert_ne!(schemas[0], schemas[1]);
    assert_ne!(schemas[1], schemas[2]);
}

#[test]
fn available_delay_reads_the_supplied_clock() {
    let clock = rume_foundation::time::TestClock::frozen_at(rume_foundation::time::now());
    let mut job = parse_queued_row(
        &sample_row(),
        Duration::from_secs(60),
        RowOverrides::default(),
        &clock,
    )
    .expect("row parses");

    job.available_at = clock.monotonic_now() + Duration::from_secs(5);
    assert_eq!(job.available_delay(&clock), Duration::from_secs(5));

    clock.advance(Duration::from_secs(5));
    assert_eq!(
        job.available_delay(&clock),
        Duration::ZERO,
        "the supplied clock must decide when the job is eligible"
    );
}
