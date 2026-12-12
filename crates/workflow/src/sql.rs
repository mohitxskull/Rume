//! SQL-backed workflow store.
//!
//! Uses [`rume_data::persistence::DatabaseBackend`] so SQLite, PostgreSQL, and
//! MySQL share one implementation. Journal commits run in a transaction with a
//! row lock (or SQLite's `BEGIN IMMEDIATE`) so two advances cannot lose entries.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rume_data::persistence::{
    DatabaseBackend, DatabaseTransaction, DbRow, DbValue, DialectAssets, Migration, Migrator,
    PersistenceError, SqlDialect,
};
use sea_query::{
    Alias, Cond, Expr, ExprTrait, LockType, MysqlQueryBuilder, Order, PostgresQueryBuilder, Query,
    SelectStatement, SqliteQueryBuilder,
};

use crate::entry::Entry;
use crate::store::{
    BoxFuture, CLAIM_PENDING_GRACE_MS, Commit, NewRun, RunFilter, RunId, RunRecord, RunStatus,
    Store, StoreError, lease_deadline,
};

/// Migration ID for the workflow journal schema.
pub const WORKFLOW_MIGRATION_ID: &str = "20261203_001_rume_workflow_runs";

/// Migration ID for the advance lease columns.
pub const WORKFLOW_LEASE_MIGRATION_ID: &str = "20261204_001_rume_workflow_run_leases";

/// Migration ID for run tenant ownership.
pub const WORKFLOW_TENANT_MIGRATION_ID: &str = "20261205_001_rume_workflow_run_tenants";

/// Migration ID for the normalized workflow journal.
pub const WORKFLOW_ENTRIES_MIGRATION_ID: &str = "20261206_001_rume_workflow_entries";

/// Migration ID for the journal's cascade foreign key to its run.
pub const WORKFLOW_ENTRIES_CASCADE_MIGRATION_ID: &str =
    "20261211_001_rume_workflow_entries_cascade";

const WORKFLOW_MIGRATION_DOWN: &str =
    include_str!("../sql/common/workflow_runs_migration_down.sql");
const PG_WORKFLOW_SCHEMA: &str = include_str!("../sql/postgres/workflow_runs_schema.sql");
const MYSQL_WORKFLOW_SCHEMA: &str = include_str!("../sql/mysql/workflow_runs_schema.sql");
const SQLITE_WORKFLOW_SCHEMA: &str = include_str!("../sql/sqlite/workflow_runs_schema.sql");
const PG_WORKFLOW_LEASE_SCHEMA: &str =
    include_str!("../sql/postgres/workflow_runs_lease_schema.sql");
const MYSQL_WORKFLOW_LEASE_SCHEMA: &str =
    include_str!("../sql/mysql/workflow_runs_lease_schema.sql");
const SQLITE_WORKFLOW_LEASE_SCHEMA: &str =
    include_str!("../sql/sqlite/workflow_runs_lease_schema.sql");
const PG_WORKFLOW_LEASE_DOWN: &str = include_str!("../sql/postgres/workflow_runs_lease_down.sql");
const MYSQL_WORKFLOW_LEASE_DOWN: &str = include_str!("../sql/mysql/workflow_runs_lease_down.sql");
const SQLITE_WORKFLOW_LEASE_DOWN: &str = include_str!("../sql/sqlite/workflow_runs_lease_down.sql");
/// Every SQL asset of the normalized workflow journal, one set per dialect.
///
/// Adding a dialect is a compile error in [`DialectAssets::for_dialect`];
/// adding an asset here is a compile error until all three constructors set it.
#[derive(Clone, Copy)]
struct WorkflowEntriesAssets {
    schema: &'static str,
    down: &'static str,
    append: &'static str,
    select: &'static str,
    delete: &'static str,
    cascade: &'static str,
    cascade_down: &'static str,
}

static WORKFLOW_ENTRIES_ASSETS: DialectAssets<WorkflowEntriesAssets> = DialectAssets::new(
    WorkflowEntriesAssets {
        schema: include_str!("../sql/postgres/workflow_entries_schema.sql"),
        down: include_str!("../sql/postgres/workflow_entries_down.sql"),
        append: include_str!("../sql/postgres/workflow_entries_append.sql"),
        select: include_str!("../sql/postgres/workflow_entries_select.sql"),
        delete: include_str!("../sql/postgres/workflow_entries_delete.sql"),
        cascade: include_str!("../sql/postgres/workflow_entries_cascade_schema.sql"),
        cascade_down: include_str!("../sql/postgres/workflow_entries_cascade_down.sql"),
    },
    WorkflowEntriesAssets {
        schema: include_str!("../sql/mysql/workflow_entries_schema.sql"),
        down: include_str!("../sql/mysql/workflow_entries_down.sql"),
        append: include_str!("../sql/mysql/workflow_entries_append.sql"),
        select: include_str!("../sql/mysql/workflow_entries_select.sql"),
        delete: include_str!("../sql/mysql/workflow_entries_delete.sql"),
        cascade: include_str!("../sql/mysql/workflow_entries_cascade_schema.sql"),
        cascade_down: include_str!("../sql/mysql/workflow_entries_cascade_down.sql"),
    },
    WorkflowEntriesAssets {
        schema: include_str!("../sql/sqlite/workflow_entries_schema.sql"),
        down: include_str!("../sql/sqlite/workflow_entries_down.sql"),
        append: include_str!("../sql/sqlite/workflow_entries_append.sql"),
        select: include_str!("../sql/sqlite/workflow_entries_select.sql"),
        delete: include_str!("../sql/sqlite/workflow_entries_delete.sql"),
        cascade: include_str!("../sql/sqlite/workflow_entries_cascade_schema.sql"),
        cascade_down: include_str!("../sql/sqlite/workflow_entries_cascade_down.sql"),
    },
);
/// Every schema-level SQL asset of the workflow run table, one set per dialect.
#[derive(Clone, Copy)]
struct WorkflowRunsAssets {
    schema: &'static str,
    lease_schema: &'static str,
    lease_down: &'static str,
    tenant_schema: &'static str,
    insert: &'static str,
    insert_tenant: &'static str,
    select_commit_state_for_update: &'static str,
    update: &'static str,
    renew_lease: &'static str,
    release_lease: &'static str,
    cancel: &'static str,
    retry: &'static str,
    prunable_ids: &'static str,
    prune: &'static str,
    claim_lease_update: &'static str,
    db_now: &'static str,
}

static WORKFLOW_RUNS_ASSETS: DialectAssets<WorkflowRunsAssets> = DialectAssets::new(
    WorkflowRunsAssets {
        schema: PG_WORKFLOW_SCHEMA,
        lease_schema: PG_WORKFLOW_LEASE_SCHEMA,
        lease_down: PG_WORKFLOW_LEASE_DOWN,
        tenant_schema: PG_WORKFLOW_TENANT_SCHEMA,
        insert: PG_WORKFLOW_INSERT,
        insert_tenant: PG_WORKFLOW_INSERT_TENANT,
        select_commit_state_for_update: PG_WORKFLOW_SELECT_COMMIT_STATE_FOR_UPDATE,
        update: PG_WORKFLOW_UPDATE,
        renew_lease: PG_WORKFLOW_RENEW_LEASE,
        release_lease: PG_WORKFLOW_RELEASE_LEASE,
        cancel: PG_WORKFLOW_CANCEL,
        retry: PG_WORKFLOW_RETRY,
        prunable_ids: PG_WORKFLOW_PRUNE_IDS,
        prune: PG_WORKFLOW_PRUNE,
        claim_lease_update: PG_WORKFLOW_CLAIM_LEASE_UPDATE,
        db_now: "(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT",
    },
    WorkflowRunsAssets {
        schema: MYSQL_WORKFLOW_SCHEMA,
        lease_schema: MYSQL_WORKFLOW_LEASE_SCHEMA,
        lease_down: MYSQL_WORKFLOW_LEASE_DOWN,
        tenant_schema: MYSQL_WORKFLOW_TENANT_SCHEMA,
        insert: WORKFLOW_INSERT,
        insert_tenant: WORKFLOW_INSERT_TENANT,
        select_commit_state_for_update: MYSQL_WORKFLOW_SELECT_COMMIT_STATE_FOR_UPDATE,
        update: WORKFLOW_UPDATE,
        renew_lease: WORKFLOW_RENEW_LEASE,
        release_lease: WORKFLOW_RELEASE_LEASE,
        cancel: WORKFLOW_CANCEL,
        retry: WORKFLOW_RETRY,
        prunable_ids: WORKFLOW_PRUNE_IDS,
        prune: WORKFLOW_PRUNE,
        claim_lease_update: WORKFLOW_CLAIM_LEASE_UPDATE,
        db_now: "CAST(UNIX_TIMESTAMP(NOW(3)) * 1000 AS SIGNED)",
    },
    WorkflowRunsAssets {
        schema: SQLITE_WORKFLOW_SCHEMA,
        lease_schema: SQLITE_WORKFLOW_LEASE_SCHEMA,
        lease_down: SQLITE_WORKFLOW_LEASE_DOWN,
        tenant_schema: SQLITE_WORKFLOW_TENANT_SCHEMA,
        insert: WORKFLOW_INSERT,
        insert_tenant: WORKFLOW_INSERT_TENANT,
        select_commit_state_for_update: SQLITE_WORKFLOW_SELECT_COMMIT_STATE_FOR_UPDATE,
        update: WORKFLOW_UPDATE,
        renew_lease: WORKFLOW_RENEW_LEASE,
        release_lease: WORKFLOW_RELEASE_LEASE,
        cancel: WORKFLOW_CANCEL,
        retry: WORKFLOW_RETRY,
        prunable_ids: WORKFLOW_PRUNE_IDS,
        prune: WORKFLOW_PRUNE,
        claim_lease_update: WORKFLOW_CLAIM_LEASE_UPDATE,
        db_now: "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)",
    },
);
const PG_WORKFLOW_RUNS_FENCE_LEASE: &str =
    include_str!("../sql/postgres/workflow_runs_fence_lease.sql");
const PG_WORKFLOW_RUNS_FENCE_LEASE_TENANT: &str =
    include_str!("../sql/postgres/workflow_runs_fence_lease_tenant.sql");
const MYSQL_WORKFLOW_RUNS_FENCE_LEASE: &str =
    include_str!("../sql/mysql/workflow_runs_fence_lease.sql");
const MYSQL_WORKFLOW_RUNS_FENCE_LEASE_TENANT: &str =
    include_str!("../sql/mysql/workflow_runs_fence_lease_tenant.sql");
const SQLITE_WORKFLOW_RUNS_FENCE_LEASE: &str =
    include_str!("../sql/sqlite/workflow_runs_fence_lease.sql");
const SQLITE_WORKFLOW_RUNS_FENCE_LEASE_TENANT: &str =
    include_str!("../sql/sqlite/workflow_runs_fence_lease_tenant.sql");
const PG_WORKFLOW_TENANT_SCHEMA: &str =
    include_str!("../sql/postgres/workflow_runs_tenant_schema.sql");
const MYSQL_WORKFLOW_TENANT_SCHEMA: &str =
    include_str!("../sql/mysql/workflow_runs_tenant_schema.sql");
const SQLITE_WORKFLOW_TENANT_SCHEMA: &str =
    include_str!("../sql/sqlite/workflow_runs_tenant_schema.sql");
const PG_WORKFLOW_INSERT: &str = include_str!("../sql/postgres/workflow_runs_insert.sql");
const WORKFLOW_INSERT: &str = include_str!("../sql/common/workflow_runs_insert.sql");
const PG_WORKFLOW_INSERT_TENANT: &str =
    include_str!("../sql/postgres/workflow_runs_insert_tenant.sql");
const WORKFLOW_INSERT_TENANT: &str = include_str!("../sql/common/workflow_runs_insert_tenant.sql");
const PG_WORKFLOW_SELECT_COMMIT_STATE_FOR_UPDATE: &str =
    include_str!("../sql/postgres/workflow_runs_select_commit_state_for_update.sql");
const MYSQL_WORKFLOW_SELECT_COMMIT_STATE_FOR_UPDATE: &str =
    include_str!("../sql/mysql/workflow_runs_select_commit_state_for_update.sql");
const SQLITE_WORKFLOW_SELECT_COMMIT_STATE_FOR_UPDATE: &str =
    include_str!("../sql/sqlite/workflow_runs_select_commit_state_for_update.sql");
const PG_WORKFLOW_UPDATE: &str = include_str!("../sql/postgres/workflow_runs_update.sql");
const WORKFLOW_UPDATE: &str = include_str!("../sql/common/workflow_runs_update.sql");
const PG_WORKFLOW_RENEW_LEASE: &str = include_str!("../sql/postgres/workflow_runs_renew_lease.sql");
const WORKFLOW_RENEW_LEASE: &str = include_str!("../sql/common/workflow_runs_renew_lease.sql");
const PG_WORKFLOW_RELEASE_LEASE: &str =
    include_str!("../sql/postgres/workflow_runs_release_lease.sql");
const WORKFLOW_RELEASE_LEASE: &str = include_str!("../sql/common/workflow_runs_release_lease.sql");
const PG_WORKFLOW_CANCEL: &str = include_str!("../sql/postgres/workflow_runs_cancel.sql");
const WORKFLOW_CANCEL: &str = include_str!("../sql/common/workflow_runs_cancel.sql");
const PG_WORKFLOW_RETRY: &str = include_str!("../sql/postgres/workflow_runs_retry.sql");
const WORKFLOW_RETRY: &str = include_str!("../sql/common/workflow_runs_retry.sql");
const PG_WORKFLOW_PRUNE: &str = include_str!("../sql/postgres/workflow_runs_prune.sql");
const WORKFLOW_PRUNE: &str = include_str!("../sql/common/workflow_runs_prune.sql");
const WORKFLOW_PRUNE_IDS: &str = include_str!("../sql/common/workflow_runs_prunable_ids.sql");
const PG_WORKFLOW_PRUNE_IDS: &str = include_str!("../sql/postgres/workflow_runs_prunable_ids.sql");
const PG_WORKFLOW_CLAIM_LEASE_UPDATE: &str =
    include_str!("../sql/postgres/workflow_runs_claim_lease_update.sql");
const WORKFLOW_CLAIM_LEASE_UPDATE: &str =
    include_str!("../sql/common/workflow_runs_claim_lease_update.sql");

/// Returns the workflow journal migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    vec![
        Migration::from_sql(
            WORKFLOW_MIGRATION_ID,
            "Initialize Rume workflow runs",
            WORKFLOW_RUNS_ASSETS.for_dialect(dialect).schema,
        )
        .with_down(WORKFLOW_MIGRATION_DOWN),
        Migration::from_sql(
            WORKFLOW_LEASE_MIGRATION_ID,
            "Add advance leases to Rume workflow runs",
            WORKFLOW_RUNS_ASSETS.for_dialect(dialect).lease_schema,
        )
        .with_down(WORKFLOW_RUNS_ASSETS.for_dialect(dialect).lease_down),
        Migration::from_sql(
            WORKFLOW_TENANT_MIGRATION_ID,
            "Add tenant ownership to Rume workflow runs",
            WORKFLOW_RUNS_ASSETS.for_dialect(dialect).tenant_schema,
        ),
        Migration::from_sql(
            WORKFLOW_ENTRIES_MIGRATION_ID,
            "Add the normalized Rume workflow journal",
            WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).schema,
        )
        .with_down(WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).down),
        // Why: a separate append-only migration; the entries schema above is
        // already applied on deployed databases and its checksum must not change.
        Migration::from_sql(
            WORKFLOW_ENTRIES_CASCADE_MIGRATION_ID,
            "Cascade Rume workflow journal entries with their run",
            WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).cascade,
        )
        .with_down(WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).cascade_down),
    ]
}

/// Migration registry for the workflow tables, selected by dialect.
pub fn migrator(dialect: SqlDialect) -> Migrator {
    Migrator::new().add_migrations(migrations(dialect))
}

// Why: the lease columns are a separate append-only migration so the original
// `WORKFLOW_MIGRATION_ID` checksum never changes on deployed databases.
// Why: append-only tenant migration; legacy rows keep `tenant_id = NULL`, which is
// the single-tenant contract, so no destructive backfill is required.
const COLUMNS: &str = "id, tenant_id, name, input, status, entries, output, error, wake_at, lease_token, leased_until, created_at, updated_at";

/// Returns `AND tenant_id IS NULL` for unscoped operations or
/// `AND tenant_id = <placeholder>` for a tenant.
///
/// `next_index` is the 1-based placeholder index the predicate would use; only
/// PostgreSQL numbers placeholders, so MySQL/SQLite ignore it.
fn tenant_clause(dialect: SqlDialect, next_index: usize, tenant: Option<&str>) -> String {
    let condition = tenant_condition(dialect, next_index, tenant);
    let mut stmt = Query::select();
    stmt.expr(Expr::cust("1")).cond_where(condition);
    let rendered = render_select(&stmt, dialect);
    rendered
        .split_once(" WHERE ")
        .map(|(_, predicate)| predicate.to_string())
        .unwrap_or_default()
}

/// Tenant predicate as a `sea-query` condition.
fn tenant_condition(dialect: SqlDialect, next_index: usize, tenant: Option<&str>) -> Cond {
    match tenant {
        Some(_) => Cond::all().add(Expr::cust(format!(
            "tenant_id = {}",
            dialect.placeholder(next_index)
        ))),
        None => Cond::all().add(Expr::cust("tenant_id IS NULL")),
    }
}

fn render_select(stmt: &SelectStatement, dialect: SqlDialect) -> String {
    match dialect {
        SqlDialect::Postgres => stmt.to_string(PostgresQueryBuilder),
        SqlDialect::MySql => stmt.to_string(MysqlQueryBuilder),
        SqlDialect::Sqlite => stmt.to_string(SqliteQueryBuilder),
    }
}

/// Appends a tenant predicate to `sql`, keeping a trailing `FOR UPDATE` clause last.
fn with_tenant_clause(
    dialect: SqlDialect,
    sql: &str,
    next_index: usize,
    tenant: Option<&str>,
) -> String {
    let clause = tenant_clause(dialect, next_index, tenant);
    let clause = if clause.is_empty() {
        clause
    } else {
        format!("AND {clause}")
    };
    match sql.find(" FOR UPDATE") {
        Some(pos) => format!("{} {} {}", &sql[..pos], clause, &sql[pos..]),
        None => format!("{sql} {clause}"),
    }
}

fn select_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let mut stmt = Query::select();
    stmt.expr(Expr::cust(COLUMNS))
        .from(Alias::new("rume_workflow_runs"))
        .and_where(Expr::cust("id").eq(Expr::cust(dialect.placeholder(1))))
        .cond_where(tenant_condition(dialect, 2, tenant));
    render_select(&stmt, dialect)
}

fn select_for_update_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let mut stmt = Query::select();
    stmt.expr(Expr::cust(COLUMNS))
        .from(Alias::new("rume_workflow_runs"))
        .and_where(Expr::cust("id").eq(Expr::cust(dialect.placeholder(1))))
        .cond_where(tenant_condition(dialect, 2, tenant));
    if matches!(dialect, SqlDialect::Postgres | SqlDialect::MySql) {
        stmt.lock(LockType::Update);
    }
    render_select(&stmt, dialect)
}

fn select_commit_state_for_update_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS
        .for_dialect(dialect)
        .select_commit_state_for_update;
    with_tenant_clause(dialect, base, 2, tenant)
}

fn update_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).update;
    let base = base.replace("{db_now}", db_now_expr(dialect));
    with_tenant_clause(dialect, &base, 8, tenant)
}

fn renew_lease_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).renew_lease;
    let base = base.replace("{db_now}", db_now_expr(dialect));
    with_tenant_clause(dialect, &base, 4, tenant)
}

fn release_lease_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).release_lease;
    with_tenant_clause(dialect, base, 3, tenant)
}

fn list_sql(dialect: SqlDialect, filter: &RunFilter) -> (String, Vec<DbValue>) {
    list_sql_scoped(dialect, filter, None)
}

fn list_sql_for_tenant(
    dialect: SqlDialect,
    filter: &RunFilter,
    tenant: &str,
) -> (String, Vec<DbValue>) {
    list_sql_scoped(dialect, filter, Some(tenant))
}

fn list_sql_scoped(
    dialect: SqlDialect,
    filter: &RunFilter,
    tenant: Option<&str>,
) -> (String, Vec<DbValue>) {
    let mut params = Vec::new();
    let mut clauses = Vec::new();

    if let Some(status) = filter.status {
        params.push(DbValue::Text(status.as_str().to_string()));
        clauses.push(format!("status = {}", dialect.placeholder(params.len())));
    }
    if let Some(name) = &filter.name {
        params.push(DbValue::Text(name.clone()));
        clauses.push(format!("name = {}", dialect.placeholder(params.len())));
    }
    match tenant {
        Some(tenant) => {
            params.push(DbValue::Text(tenant.to_string()));
            clauses.push(format!("tenant_id = {}", dialect.placeholder(params.len())));
        }
        None => clauses.push("tenant_id IS NULL".to_string()),
    }

    let mut stmt = Query::select();
    stmt.expr(Expr::cust(COLUMNS))
        .from(Alias::new("rume_workflow_runs"))
        .and_where(Expr::cust(clauses.join(" AND ")))
        .order_by_expr(Expr::cust("created_at"), Order::Desc)
        .order_by_expr(Expr::cust("id"), Order::Desc);
    let mut sql = render_select(&stmt, dialect);

    if let Some(limit) = filter.limit {
        params.push(DbValue::Int(i64::try_from(limit).unwrap_or(i64::MAX)));
        sql.push_str(" LIMIT ");
        sql.push_str(&dialect.placeholder(params.len()));
    }

    (sql, params)
}

fn cancel_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).cancel;
    with_tenant_clause(dialect, base, 5, tenant)
}

fn retry_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).retry;
    with_tenant_clause(dialect, base, 4, tenant)
}

fn prunable_ids_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).prunable_ids;
    with_tenant_clause(dialect, base, 2, tenant)
}

fn prune_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).prune;
    with_tenant_clause(dialect, base, 2, tenant)
}

fn overdue_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let mut stmt = Query::select();
    stmt.expr(Expr::cust(COLUMNS))
        .from(Alias::new("rume_workflow_runs"))
        .and_where(Expr::cust("status = 'sleeping'"))
        .and_where(Expr::cust("wake_at IS NOT NULL"))
        .and_where(Expr::cust(format!("wake_at <= {}", dialect.placeholder(1))))
        .cond_where(tenant_condition(dialect, 2, tenant))
        .order_by_expr(Expr::cust("wake_at"), Order::Asc)
        .order_by_expr(Expr::cust("id"), Order::Asc);
    render_select(&stmt, dialect)
}

/// Database-server wall clock in epoch milliseconds.
fn db_now_expr(dialect: SqlDialect) -> &'static str {
    WORKFLOW_RUNS_ASSETS.for_dialect(dialect).db_now
}

// Why: the recovery claim is system-wide and must see runs of every tenant;
// each row's tenant_id is returned so the advance runs under that scope.
//
// Selection uses the database clock, never the caller's: a skewed recovery
// host must not strand crashed `pending` runs (`wake_at IS NULL`), retried runs,
// or expired advance leases. `leased_until` only decides eligibility when
// `wake_at` is absent, because a recovery claim leases through `wake_at`
// without touching the advance lease columns.
fn claim_select_sql(dialect: SqlDialect) -> String {
    let db_now = db_now_expr(dialect);
    let predicate = format!(
        "status NOT IN ('completed', 'failed', 'cancelled') \
         AND ( \
           (wake_at IS NOT NULL AND wake_at <= {db_now}) \
           OR (wake_at IS NULL AND leased_until IS NOT NULL AND leased_until <= {db_now}) \
           OR (status = 'pending' AND wake_at IS NULL \
               AND (leased_until IS NULL OR leased_until <= {db_now}) \
               AND updated_at <= {db_now} - {CLAIM_PENDING_GRACE_MS}) \
         )"
    );
    let mut stmt = Query::select();
    stmt.expr(Expr::cust(COLUMNS))
        .from(Alias::new("rume_workflow_runs"))
        .and_where(Expr::cust(predicate))
        .order_by_expr(Expr::cust("COALESCE(wake_at, updated_at)"), Order::Asc)
        .order_by_expr(Expr::cust("id"), Order::Asc);
    let mut sql = render_select(&stmt, dialect);
    sql.push_str(" LIMIT ");
    sql.push_str(&dialect.placeholder(1));
    // Why: `LIMIT` must precede the row lock, so the lock is appended after
    // rendering rather than set on the `sea-query` statement.
    if matches!(dialect, SqlDialect::Postgres | SqlDialect::MySql) {
        sql.push_str(" FOR UPDATE SKIP LOCKED");
    }
    sql
}

fn claim_update_sql(dialect: SqlDialect) -> String {
    let db_now = db_now_expr(dialect);
    let mut stmt = Query::update();
    stmt.table(Alias::new("rume_workflow_runs"))
        .value(
            Alias::new("wake_at"),
            Expr::cust(format!("{db_now} + {}", dialect.placeholder(1))),
        )
        .and_where(Expr::cust("id").eq(Expr::cust(dialect.placeholder(2))))
        .cond_where(Expr::cust(format!(
            "wake_at IS NULL OR wake_at <= {db_now}"
        )));
    match dialect {
        SqlDialect::Postgres => stmt.to_string(PostgresQueryBuilder),
        SqlDialect::MySql => stmt.to_string(MysqlQueryBuilder),
        SqlDialect::Sqlite => stmt.to_string(SqliteQueryBuilder),
    }
}

/// Fence-lease statements per dialect, with and without a tenant predicate.
#[derive(Clone, Copy)]
struct FenceLeaseSql {
    unscoped: &'static str,
    tenant: &'static str,
}

static FENCE_LEASE_SQL: DialectAssets<FenceLeaseSql> = DialectAssets::new(
    FenceLeaseSql {
        unscoped: PG_WORKFLOW_RUNS_FENCE_LEASE,
        tenant: PG_WORKFLOW_RUNS_FENCE_LEASE_TENANT,
    },
    FenceLeaseSql {
        unscoped: MYSQL_WORKFLOW_RUNS_FENCE_LEASE,
        tenant: MYSQL_WORKFLOW_RUNS_FENCE_LEASE_TENANT,
    },
    FenceLeaseSql {
        unscoped: SQLITE_WORKFLOW_RUNS_FENCE_LEASE,
        tenant: SQLITE_WORKFLOW_RUNS_FENCE_LEASE_TENANT,
    },
);

fn fence_lease_sql(dialect: SqlDialect, tenant: bool) -> &'static str {
    let assets = FENCE_LEASE_SQL.for_dialect(dialect);
    if tenant {
        assets.tenant
    } else {
        assets.unscoped
    }
}

fn entry_columns(
    entry: &Entry,
) -> Result<(&'static str, String, &'static str, String, Option<String>), StoreError> {
    let (status, error) = match entry {
        Entry::Step { status, error, .. } => (
            match status {
                crate::entry::StepStatus::Completed => "completed",
                crate::entry::StepStatus::Failed => "failed",
            },
            error.clone(),
        ),
        _ => ("recorded", None),
    };
    let payload = serde_json::to_string(entry)
        .map_err(|err| StoreError::Backend(format!("serialize workflow entry: {err}")))?;
    Ok((entry.kind(), entry.key(), status, payload, error))
}

fn claim_lease_update_sql(dialect: SqlDialect, tenant: Option<&str>) -> String {
    let base = WORKFLOW_RUNS_ASSETS.for_dialect(dialect).claim_lease_update;
    let base = base.replace("{db_now}", db_now_expr(dialect));
    with_tenant_clause(dialect, &base, 4, tenant)
}

fn persistence_error(err: PersistenceError) -> StoreError {
    StoreError::Backend(err.to_string())
}

fn from_millis(ms: i64) -> Result<DateTime<Utc>, StoreError> {
    DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| StoreError::Backend(format!("invalid timestamp {ms}")))
}

fn row_to_record(row: DbRow) -> Result<RunRecord, StoreError> {
    let id = row.get::<String>("id").map_err(persistence_error)?;
    let name = row.get::<String>("name").map_err(persistence_error)?;
    let input = row.get::<Vec<u8>>("input").map_err(persistence_error)?;
    let status_raw = row.get::<String>("status").map_err(persistence_error)?;
    let status = RunStatus::parse(&status_raw)
        .ok_or_else(|| StoreError::Backend(format!("unknown workflow status '{status_raw}'")))?;
    let entries_raw = row.get::<String>("entries").map_err(persistence_error)?;
    let entries: Vec<Entry> = serde_json::from_str(&entries_raw)
        .map_err(|err| StoreError::Backend(format!("corrupt workflow entries: {err}")))?;
    let output = row
        .get::<Option<Vec<u8>>>("output")
        .map_err(persistence_error)?;
    let error = row
        .get::<Option<String>>("error")
        .map_err(persistence_error)?;
    let wake_at = match row
        .get::<Option<i64>>("wake_at")
        .map_err(persistence_error)?
    {
        Some(ms) => Some(from_millis(ms)?),
        None => None,
    };
    let lease_token = row
        .get::<Option<String>>("lease_token")
        .map_err(persistence_error)?;
    let leased_until = match row
        .get::<Option<i64>>("leased_until")
        .map_err(persistence_error)?
    {
        Some(ms) => Some(from_millis(ms)?),
        None => None,
    };
    let created_at = from_millis(row.get::<i64>("created_at").map_err(persistence_error)?)?;
    let updated_at = from_millis(row.get::<i64>("updated_at").map_err(persistence_error)?)?;

    Ok(RunRecord {
        id: RunId::from(id),
        tenant_id: row
            .get::<Option<String>>("tenant_id")
            .map_err(persistence_error)?,
        name,
        input,
        status,
        entries,
        output,
        error,
        wake_at,
        lease_token,
        leased_until,
        created_at,
        updated_at,
    })
}

/// SQL-backed [`Store`] for any [`DatabaseBackend`].
#[derive(Debug, Clone)]
pub struct SqlWorkflowStore<B: DatabaseBackend> {
    backend: Arc<B>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl<B: DatabaseBackend> SqlWorkflowStore<B> {
    /// Creates a store over `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for transitions that stamp a caller-side timestamp.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns the backing database.
    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    /// Runs the workflow migrations and returns a store over `backend`.
    pub async fn from_migrated(backend: Arc<B>) -> Result<Self, StoreError> {
        migrator(backend.dialect())
            .run_pending(backend.as_ref())
            .await
            .map_err(persistence_error)?;
        Ok(Self::new(backend))
    }
}

impl<B: DatabaseBackend> Store for SqlWorkflowStore<B> {
    fn create(&self, run: NewRun) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move { self.create_scoped(run, None).await })
    }

    fn create_in_tx<'a>(
        &'a self,
        tx: &'a mut dyn DatabaseTransaction,
        run: NewRun,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let created_ms = run.created_at.timestamp_millis();
            let dialect = tx.dialect();
            let params = vec![
                DbValue::Text(run.id.as_str().to_string()),
                DbValue::Text(run.name),
                DbValue::Bytes(run.input),
                DbValue::Text(RunStatus::Pending.as_str().to_string()),
                DbValue::Text("[]".to_string()),
                DbValue::Null,
                DbValue::Null,
                DbValue::Null,
                DbValue::Null,
                DbValue::Null,
                DbValue::Int(created_ms),
                DbValue::Int(created_ms),
            ];
            // Why: a run created inside a caller transaction uses the
            // single-tenant insert; tenant-scoped transactional starts are not
            // part of this contract.
            tx.execute_params(WORKFLOW_RUNS_ASSETS.for_dialect(dialect).insert, &params)
                .await
                .map_err(persistence_error)?;
            Ok(())
        })
    }

    fn create_for_tenant(
        &self,
        run: NewRun,
        tenant: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { self.create_scoped(run, Some(&tenant)).await })
    }

    fn load(&self, id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        Box::pin(async move { self.load_scoped(&id, None).await })
    }

    fn load_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { self.load_scoped(&id, Some(&tenant)).await })
    }

    fn claim_run(
        &self,
        id: &RunId,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        Box::pin(async move { self.claim_run_scoped(&id, None, lease, now).await })
    }

    fn claim_run_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { self.claim_run_scoped(&id, Some(&tenant), lease, now).await })
    }

    fn renew_lease(
        &self,
        id: &RunId,
        token: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        let token = token.to_string();
        Box::pin(async move { self.renew_lease_scoped(&id, None, &token, lease, now).await })
    }

    fn renew_lease_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        token: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        let token = token.to_string();
        Box::pin(async move {
            self.renew_lease_scoped(&id, Some(&tenant), &token, lease, now)
                .await
        })
    }

    fn release_lease(&self, id: &RunId, token: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        let token = token.to_string();
        Box::pin(async move { self.release_lease_scoped(&id, None, &token).await })
    }

    fn release_lease_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        token: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        let token = token.to_string();
        Box::pin(async move { self.release_lease_scoped(&id, Some(&tenant), &token).await })
    }

    fn commit(&self, id: &RunId, commit: Commit) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        Box::pin(async move { self.commit_scoped(&id, None, commit).await })
    }

    fn commit_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        commit: Commit,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { self.commit_scoped(&id, Some(&tenant), commit).await })
    }

    fn list(&self, filter: RunFilter) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        Box::pin(async move { self.list_scoped(filter, None).await })
    }

    fn list_for_tenant(
        &self,
        filter: RunFilter,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { self.list_scoped(filter, Some(&tenant)).await })
    }

    fn cancel(
        &self,
        id: &RunId,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        Box::pin(async move { self.cancel_scoped(&id, None, reason).await })
    }

    fn cancel_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { self.cancel_scoped(&id, Some(&tenant), reason).await })
    }

    fn append_entry_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        lease_token: &str,
        entry: Entry,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        let tenant = tenant.map(str::to_string);
        let lease_token = lease_token.to_string();
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let tx = self
                .backend
                .begin_immediate_transaction()
                .await
                .map_err(persistence_error)?;

            let fence_params = match &tenant {
                Some(tenant) => vec![
                    DbValue::from(id.as_str()),
                    DbValue::from(lease_token.as_str()),
                    DbValue::from(tenant.as_str()),
                ],
                None => vec![
                    DbValue::from(id.as_str()),
                    DbValue::from(lease_token.as_str()),
                ],
            };
            // Why reorder for MySQL/SQLite: their fence SQL scopes tenant before token.
            let fence_params = if matches!(dialect, SqlDialect::Postgres) || tenant.is_none() {
                fence_params
            } else {
                vec![
                    fence_params[0].clone(),
                    fence_params[2].clone(),
                    fence_params[1].clone(),
                ]
            };
            match tx
                .fetch_optional(fence_lease_sql(dialect, tenant.is_some()), &fence_params)
                .await
            {
                Ok(Some(_)) => {}
                Ok(None) => {
                    let _ = tx.rollback().await;
                    return Err(StoreError::LeaseLost(id));
                }
                Err(err) => {
                    let _ = tx.rollback().await;
                    return Err(persistence_error(err));
                }
            }

            let (kind, key, status, payload, error) = entry_columns(&entry)?;
            let error = error.map_or(DbValue::Null, DbValue::from);
            let params = match dialect {
                SqlDialect::Postgres => vec![
                    DbValue::from(id.as_str()),
                    DbValue::from(kind),
                    DbValue::from(key),
                    DbValue::from(status),
                    DbValue::from(payload),
                    error,
                ],
                SqlDialect::MySql | SqlDialect::Sqlite => vec![
                    DbValue::from(id.as_str()),
                    DbValue::from(kind),
                    DbValue::from(key),
                    DbValue::from(status),
                    DbValue::from(payload),
                    error,
                    DbValue::from(id.as_str()),
                ],
            };
            if let Err(err) = tx
                .execute_params(WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).append, &params)
                .await
            {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }

            tx.commit().await.map_err(persistence_error)
        })
    }

    fn retry(&self, id: &RunId) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        Box::pin(async move { self.retry_scoped(&id, None).await })
    }

    fn retry_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { self.retry_scoped(&id, Some(&tenant)).await })
    }

    fn prune(&self, before: DateTime<Utc>) -> BoxFuture<'_, Result<u64, StoreError>> {
        Box::pin(async move { self.prune_scoped(before, None).await })
    }

    fn prune_for_tenant(
        &self,
        before: DateTime<Utc>,
        tenant: &str,
    ) -> BoxFuture<'_, Result<u64, StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { self.prune_scoped(before, Some(&tenant)).await })
    }

    fn overdue(&self, now: DateTime<Utc>) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        Box::pin(async move { self.overdue_scoped(now, None).await })
    }

    fn overdue_for_tenant(
        &self,
        now: DateTime<Utc>,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { self.overdue_scoped(now, Some(&tenant)).await })
    }

    fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let dialect = self.backend.dialect();
            let claimed_wake = lease_deadline(now, lease);
            let lease_ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
            let limit = i64::try_from(limit).unwrap_or(i64::MAX);

            // Why: the select and the wake-time push share one transaction. On
            // PostgreSQL/MySQL `FOR UPDATE SKIP LOCKED` hands each due row to a
            // single recovery worker; SQLite's `BEGIN IMMEDIATE` serializes the
            // writers instead.
            // Why no explicit isolation level: sqlx's pooled transaction API
            // starts `START TRANSACTION` before any statement can run, and MySQL
            // only honours `SET TRANSACTION ISOLATION LEVEL` for the *next*
            // transaction. `SKIP LOCKED` already prevents double claims.
            let tx = self
                .backend
                .begin_immediate_transaction()
                .await
                .map_err(persistence_error)?;

            let rows = match tx
                .fetch_all(&claim_select_sql(dialect), &[DbValue::Int(limit)])
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    let _ = tx.rollback().await;
                    return Err(persistence_error(err));
                }
            };

            let mut records = Vec::with_capacity(rows.len());
            for row in rows {
                let mut record = match row_to_record(row) {
                    Ok(record) => record,
                    Err(err) => {
                        let _ = tx.rollback().await;
                        return Err(err);
                    }
                };
                let params = [
                    DbValue::Int(lease_ms),
                    DbValue::Text(record.id.as_str().to_string()),
                ];
                if let Err(err) = tx.execute_params(&claim_update_sql(dialect), &params).await {
                    let _ = tx.rollback().await;
                    return Err(persistence_error(err));
                }
                record.wake_at = Some(claimed_wake);
                records.push(record);
            }

            tx.commit().await.map_err(persistence_error)?;
            Ok(records)
        })
    }
}

impl<B: DatabaseBackend> SqlWorkflowStore<B> {
    async fn create_scoped(&self, run: NewRun, tenant: Option<&str>) -> Result<(), StoreError> {
        let created_ms = run.created_at.timestamp_millis();
        let dialect = self.backend.dialect();
        let mut params = vec![
            DbValue::Text(run.id.as_str().to_string()),
            DbValue::Text(run.name),
            DbValue::Bytes(run.input),
            DbValue::Text(RunStatus::Pending.as_str().to_string()),
            DbValue::Text("[]".to_string()),
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Null,
            DbValue::Int(created_ms),
            DbValue::Int(created_ms),
        ];
        let statement = match tenant {
            Some(tenant) => {
                params.push(DbValue::Text(tenant.to_string()));
                WORKFLOW_RUNS_ASSETS.for_dialect(dialect).insert_tenant
            }
            None => WORKFLOW_RUNS_ASSETS.for_dialect(dialect).insert,
        };
        self.backend
            .execute_params(statement, &params)
            .await
            .map_err(persistence_error)?;
        Ok(())
    }

    async fn load_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
    ) -> Result<Option<RunRecord>, StoreError> {
        let mut params = vec![DbValue::Text(id.as_str().to_string())];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let row = self
            .backend
            .fetch_optional(&select_sql(self.backend.dialect(), tenant), &params)
            .await
            .map_err(persistence_error)?;

        let Some(mut record) = row.map(row_to_record).transpose()? else {
            return Ok(None);
        };
        let journal_rows = self
            .backend
            .fetch_all(
                WORKFLOW_ENTRIES_ASSETS
                    .for_dialect(self.backend.dialect())
                    .select,
                &[DbValue::Text(record.id.as_str().to_string())],
            )
            .await
            .map_err(persistence_error)?;
        merge_journal_rows(journal_rows, &mut record.entries)?;
        Ok(Some(record))
    }

    async fn claim_run_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        lease: Duration,
        _now: DateTime<Utc>,
    ) -> Result<Option<RunRecord>, StoreError> {
        let dialect = self.backend.dialect();
        let lease_ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
        let token = rume_foundation::id::uuid_v4().to_string();

        // Why: the read and the lease stamp share one transaction. On
        // PostgreSQL/MySQL the row lock serializes competing claims;
        // SQLite's `BEGIN IMMEDIATE` serializes writers instead. Both the
        // expiry check and the new deadline use the database clock, so a
        // skewed worker can neither steal a live lease nor strand an
        // expired one.
        let tx = self
            .backend
            .begin_immediate_transaction()
            .await
            .map_err(persistence_error)?;

        let mut select_params = vec![DbValue::Text(id.as_str().to_string())];
        if let Some(tenant) = tenant {
            select_params.push(DbValue::Text(tenant.to_string()));
        }
        let row = match tx
            .fetch_optional(&select_for_update_sql(dialect, tenant), &select_params)
            .await
        {
            Ok(row) => row,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };

        let Some(row) = row else {
            let _ = tx.rollback().await;
            return Ok(None);
        };
        let record = match row_to_record(row) {
            Ok(record) => record,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        if record.status.is_terminal() {
            let _ = tx.rollback().await;
            return Ok(None);
        }

        let mut params = vec![
            DbValue::Text(token),
            DbValue::Int(lease_ms),
            DbValue::Text(id.as_str().to_string()),
        ];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let affected = match tx
            .execute_params(&claim_lease_update_sql(dialect, tenant), &params)
            .await
        {
            Ok(affected) => affected,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        if affected == 0 {
            let _ = tx.rollback().await;
            return Ok(None);
        }

        // Re-read so the returned lease deadline is the database's, not the
        // caller's.
        let row = match tx
            .fetch_optional(&select_for_update_sql(dialect, tenant), &select_params)
            .await
        {
            Ok(row) => row,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        let Some(row) = row else {
            let _ = tx.rollback().await;
            return Ok(None);
        };
        let mut record = match row_to_record(row) {
            Ok(record) => record,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };

        let journal_rows = match tx
            .fetch_all(
                WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).select,
                &[DbValue::Text(id.as_str().to_string())],
            )
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        if let Err(err) = merge_journal_rows(journal_rows, &mut record.entries) {
            let _ = tx.rollback().await;
            return Err(err);
        }

        tx.commit().await.map_err(persistence_error)?;
        Ok(Some(record))
    }

    async fn renew_lease_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        token: &str,
        lease: Duration,
        _now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let lease_ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
        let mut params = vec![
            DbValue::Int(lease_ms),
            DbValue::Text(id.as_str().to_string()),
            DbValue::Text(token.to_string()),
        ];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let affected = self
            .backend
            .execute_params(&renew_lease_sql(self.backend.dialect(), tenant), &params)
            .await
            .map_err(persistence_error)?;
        Ok(affected > 0)
    }

    async fn release_lease_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        token: &str,
    ) -> Result<(), StoreError> {
        let mut params = vec![
            DbValue::Text(id.as_str().to_string()),
            DbValue::Text(token.to_string()),
        ];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        self.backend
            .execute_params(&release_lease_sql(self.backend.dialect(), tenant), &params)
            .await
            .map_err(persistence_error)?;
        Ok(())
    }

    async fn commit_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        commit: Commit,
    ) -> Result<(), StoreError> {
        let dialect = self.backend.dialect();
        let tx = self
            .backend
            .begin_immediate_transaction()
            .await
            .map_err(persistence_error)?;

        let mut select_params = vec![DbValue::Text(id.as_str().to_string())];
        if let Some(tenant) = tenant {
            select_params.push(DbValue::Text(tenant.to_string()));
        }
        let row = match tx
            .fetch_optional(
                &select_commit_state_for_update_sql(dialect, tenant),
                &select_params,
            )
            .await
        {
            Ok(row) => row,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };

        let Some(row) = row else {
            let _ = tx.rollback().await;
            return Err(StoreError::NotFound(id.clone()));
        };

        let existing_lease = match row.get::<Option<String>>("lease_token") {
            Ok(lease) => lease,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        if existing_lease != commit.lease_token {
            let _ = tx.rollback().await;
            return Err(StoreError::LeaseLost(id.clone()));
        }

        let existing = match row.get::<String>("entries") {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        let mut entries: Vec<Entry> = match serde_json::from_str(&existing) {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(StoreError::Backend(format!(
                    "corrupt workflow entries: {err}"
                )));
            }
        };
        entries.extend(commit.entries);
        let entries = match serde_json::to_string(&entries) {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(StoreError::Backend(format!(
                    "failed to serialize workflow entries: {err}"
                )));
            }
        };

        let mut params = vec![
            DbValue::Text(entries),
            DbValue::Text(commit.status.as_str().to_string()),
            commit
                .wake_at
                .map(|at| DbValue::Int(at.timestamp_millis()))
                .unwrap_or(DbValue::Null),
            commit.output.map(DbValue::Bytes).unwrap_or(DbValue::Null),
            commit.error.map(DbValue::Text).unwrap_or(DbValue::Null),
            DbValue::Int(commit.updated_at.timestamp_millis()),
            DbValue::Text(id.as_str().to_string()),
        ];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }

        let affected = match tx
            .execute_params(&update_sql(dialect, tenant), &params)
            .await
        {
            Ok(affected) => affected,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        if affected == 0 {
            // The row was selected under its lock, so a zero update means the
            // lease expired on the database clock or the run turned terminal.
            let _ = tx.rollback().await;
            return Err(StoreError::LeaseLost(id.clone()));
        }

        tx.commit().await.map_err(persistence_error)
    }

    async fn list_scoped(
        &self,
        filter: RunFilter,
        tenant: Option<&str>,
    ) -> Result<Vec<RunRecord>, StoreError> {
        let dialect = self.backend.dialect();
        let (sql, params) = match tenant {
            Some(tenant) => list_sql_for_tenant(dialect, &filter, tenant),
            None => list_sql(dialect, &filter),
        };
        let rows = self
            .backend
            .fetch_all(&sql, &params)
            .await
            .map_err(persistence_error)?;
        let mut records: Vec<RunRecord> = rows
            .into_iter()
            .map(row_to_record)
            .collect::<Result<_, _>>()?;
        for record in &mut records {
            let journal_rows = self
                .backend
                .fetch_all(
                    WORKFLOW_ENTRIES_ASSETS
                        .for_dialect(self.backend.dialect())
                        .select,
                    &[DbValue::Text(record.id.as_str().to_string())],
                )
                .await
                .map_err(persistence_error)?;
            merge_journal_rows(journal_rows, &mut record.entries)?;
        }
        Ok(records)
    }

    async fn cancel_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        reason: Option<String>,
    ) -> Result<bool, StoreError> {
        let mut params = vec![
            DbValue::Text(RunStatus::Cancelled.as_str().to_string()),
            reason.map(DbValue::Text).unwrap_or(DbValue::Null),
            DbValue::Int(self.clock.now().timestamp_millis()),
            DbValue::Text(id.as_str().to_string()),
        ];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let affected = self
            .backend
            .execute_params(&cancel_sql(self.backend.dialect(), tenant), &params)
            .await
            .map_err(persistence_error)?;
        Ok(affected > 0)
    }

    async fn retry_scoped(&self, id: &RunId, tenant: Option<&str>) -> Result<bool, StoreError> {
        let dialect = self.backend.dialect();
        let tx = self
            .backend
            .begin_immediate_transaction()
            .await
            .map_err(persistence_error)?;

        let mut select_params = vec![DbValue::Text(id.as_str().to_string())];
        if let Some(tenant) = tenant {
            select_params.push(DbValue::Text(tenant.to_string()));
        }
        let row = match tx
            .fetch_optional(
                &select_commit_state_for_update_sql(dialect, tenant),
                &select_params,
            )
            .await
        {
            Ok(row) => row,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        let Some(row) = row else {
            let _ = tx.rollback().await;
            return Ok(false);
        };
        let existing = match row.get::<String>("entries") {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        let mut entries: Vec<Entry> = match serde_json::from_str(&existing) {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(StoreError::Backend(format!(
                    "corrupt workflow entries: {err}"
                )));
            }
        };
        let journal_rows = match tx
            .fetch_all(
                WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).select,
                &[DbValue::Text(id.as_str().to_string())],
            )
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        if let Err(err) = merge_journal_rows(journal_rows, &mut entries) {
            let _ = tx.rollback().await;
            return Err(err);
        }
        crate::store::strip_failed_tail(&mut entries);
        let entries = match serde_json::to_string(&entries) {
            Ok(entries) => entries,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(StoreError::Backend(format!(
                    "failed to serialize workflow entries: {err}"
                )));
            }
        };

        let mut params = vec![
            DbValue::Text(entries),
            DbValue::Int(self.clock.now().timestamp_millis()),
            DbValue::Text(id.as_str().to_string()),
        ];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let affected = match tx
            .execute_params(&retry_sql(dialect, tenant), &params)
            .await
        {
            Ok(affected) => affected,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }
        };
        if affected == 0 {
            let _ = tx.rollback().await;
            return Ok(false);
        }

        // Why: the retained entries are now in the run's entries column; leaving
        // the journal rows would replay the failed step on the next read.
        if let Err(err) = tx
            .execute_params(
                WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).delete,
                &[DbValue::Text(id.as_str().to_string())],
            )
            .await
        {
            let _ = tx.rollback().await;
            return Err(persistence_error(err));
        }

        tx.commit().await.map_err(persistence_error)?;
        Ok(true)
    }

    async fn prune_scoped(
        &self,
        before: DateTime<Utc>,
        tenant: Option<&str>,
    ) -> Result<u64, StoreError> {
        let mut params = vec![DbValue::Int(before.timestamp_millis())];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let dialect = self.backend.dialect();
        let ids = self
            .backend
            .fetch_all(&prunable_ids_sql(dialect, tenant), &params)
            .await
            .map_err(persistence_error)?;
        let pruned = self
            .backend
            .execute_params(&prune_sql(dialect, tenant), &params)
            .await
            .map_err(persistence_error)?;
        // Why: the journal has no FK cascade, so delete it for the runs that were
        // actually pruned. Doing it after the prune keeps an orphan (safe) rather
        // than losing a live run's journal (unsafe).
        if pruned > 0 {
            for row in ids {
                let id = row.get_by_index::<String>(0).map_err(persistence_error)?;
                self.backend
                    .execute_params(
                        WORKFLOW_ENTRIES_ASSETS.for_dialect(dialect).delete,
                        &[DbValue::Text(id)],
                    )
                    .await
                    .map_err(persistence_error)?;
            }
        }
        Ok(pruned)
    }

    async fn overdue_scoped(
        &self,
        now: DateTime<Utc>,
        tenant: Option<&str>,
    ) -> Result<Vec<RunRecord>, StoreError> {
        let mut params = vec![DbValue::Int(now.timestamp_millis())];
        if let Some(tenant) = tenant {
            params.push(DbValue::Text(tenant.to_string()));
        }
        let rows = self
            .backend
            .fetch_all(&overdue_sql(self.backend.dialect(), tenant), &params)
            .await
            .map_err(persistence_error)?;
        let mut records: Vec<RunRecord> = rows
            .into_iter()
            .map(row_to_record)
            .collect::<Result<_, _>>()?;
        for record in &mut records {
            let journal_rows = self
                .backend
                .fetch_all(
                    WORKFLOW_ENTRIES_ASSETS
                        .for_dialect(self.backend.dialect())
                        .select,
                    &[DbValue::Text(record.id.as_str().to_string())],
                )
                .await
                .map_err(persistence_error)?;
            merge_journal_rows(journal_rows, &mut record.entries)?;
        }
        Ok(records)
    }
}

/// Merges the normalized per-step journal into `record`.
///
/// Why: steps are journaled to `rume_workflow_entries` instead of the run's
/// `entries` column, so every read path (claim, load, list, overdue) must merge
/// them in recorded order or completed steps would re-execute.
fn merge_journal_rows(rows: Vec<DbRow>, entries: &mut Vec<Entry>) -> Result<(), StoreError> {
    for row in rows {
        let payload = row.get_by_index::<String>(0).map_err(persistence_error)?;
        let entry = serde_json::from_str::<Entry>(&payload)
            .map_err(|err| StoreError::Backend(format!("corrupt workflow journal entry: {err}")))?;
        entries.push(entry);
    }
    Ok(())
}

/// Release an execution claim lease for a saga in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_RELEASE_CLAIM: &str =
    include_str!("../sql/mysql/saga_release_claim.sql");

// Saga store SQL (moved from rume-data).

/// Schema DDL for `rume_sagas` in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_SCHEMA: &str = include_str!("../sql/sqlite/saga_schema.sql");

/// Additive `tenant_id` column and index migration for `rume_sagas` in sqlite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_TENANT_MIGRATION: &str =
    include_str!("../sql/sqlite/saga_tenant_migration.sql");

/// Insert a new saga record in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_INSERT: &str = include_str!("../sql/sqlite/saga_insert.sql");

/// Optimistically update a saga record with version CAS in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_UPDATE_CAS: &str = include_str!("../sql/sqlite/saga_update_cas.sql");

/// Load a saga record by ID in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_LOAD: &str = include_str!("../sql/sqlite/saga_load.sql");

/// List incomplete saga records in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_LIST_INCOMPLETE: &str =
    include_str!("../sql/sqlite/saga_list_incomplete.sql");

/// Acquire an execution claim lease for a saga in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_ACQUIRE_CLAIM: &str =
    include_str!("../sql/sqlite/saga_acquire_claim.sql");

/// Renew an execution claim lease for a saga in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_RENEW_CLAIM: &str = include_str!("../sql/sqlite/saga_renew_claim.sql");

/// Release an execution claim lease for a saga in SQLite.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const SQLITE_SAGA_RELEASE_CLAIM: &str =
    include_str!("../sql/sqlite/saga_release_claim.sql");

/// Schema DDL for `rume_sagas` in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_SCHEMA: &str = include_str!("../sql/postgres/saga_schema.sql");

/// Additive `tenant_id` column and index migration for `rume_sagas` in postgres.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_TENANT_MIGRATION: &str =
    include_str!("../sql/postgres/saga_tenant_migration.sql");

/// Insert a new saga record in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_INSERT: &str = include_str!("../sql/postgres/saga_insert.sql");

/// Optimistically update a saga record with version CAS in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_UPDATE_CAS: &str = include_str!("../sql/postgres/saga_update_cas.sql");

/// Load a saga record by ID in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_LOAD: &str = include_str!("../sql/postgres/saga_load.sql");

/// List incomplete saga records in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_LIST_INCOMPLETE: &str =
    include_str!("../sql/postgres/saga_list_incomplete.sql");

/// Acquire an execution claim lease for a saga in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_ACQUIRE_CLAIM: &str =
    include_str!("../sql/postgres/saga_acquire_claim.sql");

/// Renew an execution claim lease for a saga in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_RENEW_CLAIM: &str = include_str!("../sql/postgres/saga_renew_claim.sql");

/// Release an execution claim lease for a saga in PostgreSQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const PG_SAGA_RELEASE_CLAIM: &str =
    include_str!("../sql/postgres/saga_release_claim.sql");

/// Schema DDL for `rume_sagas` in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_SCHEMA: &str = include_str!("../sql/mysql/saga_schema.sql");

/// Additive `tenant_id` column and index migration for `rume_sagas` in mysql.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_TENANT_MIGRATION: &str =
    include_str!("../sql/mysql/saga_tenant_migration.sql");

/// Insert a new saga record in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_INSERT: &str = include_str!("../sql/mysql/saga_insert.sql");

/// Optimistically update a saga record with version CAS in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_UPDATE_CAS: &str = include_str!("../sql/mysql/saga_update_cas.sql");

/// Load a saga record by ID in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_LOAD: &str = include_str!("../sql/mysql/saga_load.sql");

/// List incomplete saga records in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_LIST_INCOMPLETE: &str =
    include_str!("../sql/mysql/saga_list_incomplete.sql");

/// Acquire an execution claim lease for a saga in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_ACQUIRE_CLAIM: &str =
    include_str!("../sql/mysql/saga_acquire_claim.sql");

/// Renew an execution claim lease for a saga in MySQL.
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub(crate) const MYSQL_SAGA_RENEW_CLAIM: &str = include_str!("../sql/mysql/saga_renew_claim.sql");

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::store::InMemoryStore;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().expect("instant")
    }

    #[test]
    fn schema_and_statements_are_dialect_specific() {
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Postgres)
                .schema
                .contains("BYTEA")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::MySql)
                .schema
                .contains("LONGBLOB")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Sqlite)
                .schema
                .contains("BLOB")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Postgres)
                .schema
                .contains("CREATE INDEX IF NOT EXISTS")
        );

        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Postgres)
                .insert
                .contains("$12")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Sqlite)
                .insert
                .contains('?')
        );
        assert!(
            !WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::MySql)
                .insert
                .contains('$')
        );

        assert!(
            select_commit_state_for_update_sql(SqlDialect::Postgres, None).contains("FOR UPDATE")
        );
        assert!(select_commit_state_for_update_sql(SqlDialect::MySql, None).contains("FOR UPDATE"));
        assert!(
            !select_commit_state_for_update_sql(SqlDialect::Sqlite, None).contains("FOR UPDATE")
        );
        assert!(
            select_commit_state_for_update_sql(SqlDialect::Postgres, None).contains("lease_token")
        );
        assert!(
            select_commit_state_for_update_sql(SqlDialect::Postgres, Some("acme"))
                .contains("tenant_id = $2")
        );

        assert!(select_for_update_sql(SqlDialect::Postgres, None).ends_with("FOR UPDATE"));
        assert!(select_for_update_sql(SqlDialect::MySql, None).ends_with("FOR UPDATE"));
        assert!(!select_for_update_sql(SqlDialect::Sqlite, None).contains("FOR UPDATE"));

        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Postgres)
                .lease_schema
                .contains("lease_token")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::MySql)
                .lease_schema
                .contains("leased_until")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Sqlite)
                .lease_schema
                .contains("leased_until INTEGER")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Sqlite)
                .lease_down
                .contains("DROP COLUMN")
        );

        // Tenant ownership and the normalized journal are append-only
        // migrations for every dialect.
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql, SqlDialect::Sqlite] {
            let registered = migrations(dialect);
            assert_eq!(registered.len(), 5);
            assert_eq!(registered[2].id, WORKFLOW_TENANT_MIGRATION_ID);
            assert!(
                registered[2]
                    .up_sql
                    .as_deref()
                    .unwrap_or_default()
                    .contains("tenant_id")
            );
            assert_eq!(registered[3].id, WORKFLOW_ENTRIES_MIGRATION_ID);
            assert!(
                registered[3]
                    .up_sql
                    .as_deref()
                    .unwrap_or_default()
                    .contains("rume_workflow_entries")
            );
            assert!(registered[3].down_sql.is_some());
            assert_eq!(registered[4].id, WORKFLOW_ENTRIES_CASCADE_MIGRATION_ID);
            assert!(
                registered[4]
                    .up_sql
                    .as_deref()
                    .unwrap_or_default()
                    .contains("ON DELETE CASCADE")
            );
            assert!(registered[4].down_sql.is_some());
        }
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::Postgres)
                .tenant_schema
                .contains("CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_tenant")
        );
        assert!(
            WORKFLOW_RUNS_ASSETS
                .for_dialect(SqlDialect::MySql)
                .tenant_schema
                .contains("CREATE INDEX idx_rume_workflow_runs_tenant")
        );

        assert!(update_sql(SqlDialect::Postgres, None).contains("$7"));
        assert!(update_sql(SqlDialect::Postgres, None).contains("tenant_id IS NULL"));
        assert!(update_sql(SqlDialect::Postgres, Some("acme")).contains("tenant_id = $8"));
        assert!(
            update_sql(SqlDialect::Sqlite, None)
                .contains("WHERE id = ? AND status NOT IN ('completed', 'failed', 'cancelled')")
        );
        assert!(update_sql(SqlDialect::Sqlite, None).ends_with("AND tenant_id IS NULL"));

        let filter = RunFilter::new()
            .status(RunStatus::Failed)
            .name("wf")
            .limit(5);
        let (pg_list, pg_params) = list_sql(SqlDialect::Postgres, &filter);
        assert!(pg_list.contains("status = $1"));
        assert!(pg_list.contains("name = $2"));
        assert!(pg_list.ends_with("LIMIT $3"));
        assert_eq!(pg_params.len(), 3);

        let (sqlite_list, sqlite_params) = list_sql(SqlDialect::Sqlite, &filter);
        assert!(sqlite_list.contains("status = ? AND name = ?"));
        assert!(sqlite_list.ends_with("LIMIT ?"));
        assert_eq!(sqlite_params.len(), 3);

        let (unfiltered, no_params) = list_sql(SqlDialect::Postgres, &RunFilter::new());
        assert!(unfiltered.contains("WHERE tenant_id IS NULL"));
        assert!(!unfiltered.contains("LIMIT"));
        assert!(no_params.is_empty());

        assert!(cancel_sql(SqlDialect::Postgres, None).contains("$4"));
        assert!(cancel_sql(SqlDialect::Postgres, Some("acme")).contains("tenant_id = $5"));
        assert!(cancel_sql(SqlDialect::Sqlite, None).contains('?'));
        assert!(cancel_sql(SqlDialect::Sqlite, None).contains("lease_token = NULL"));
        assert!(retry_sql(SqlDialect::Postgres, None).contains("$3"));
        assert!(retry_sql(SqlDialect::Postgres, Some("acme")).contains("tenant_id = $4"));
        assert!(
            prune_sql(SqlDialect::MySql, None).ends_with("updated_at < ? AND tenant_id IS NULL")
        );
        assert!(
            prune_sql(SqlDialect::MySql, Some("acme"))
                .ends_with("updated_at < ? AND tenant_id = ?")
        );
        assert!(overdue_sql(SqlDialect::Postgres, None).contains("wake_at <= $1"));
        assert!(overdue_sql(SqlDialect::Postgres, Some("acme")).contains("tenant_id = $2"));
        assert!(overdue_sql(SqlDialect::Sqlite, None).contains("wake_at <= ?"));
        assert!(overdue_sql(SqlDialect::Sqlite, None).ends_with("ORDER BY wake_at ASC, id ASC"));

        assert!(claim_select_sql(SqlDialect::Postgres)
            .contains("wake_at IS NOT NULL AND wake_at <= (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT"));
        assert!(
            claim_select_sql(SqlDialect::Postgres)
                .contains("leased_until <= (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT")
        );
        assert!(claim_select_sql(SqlDialect::Postgres).contains("status = 'pending'"));
        assert!(claim_select_sql(SqlDialect::Postgres).ends_with("FOR UPDATE SKIP LOCKED"));
        assert!(claim_select_sql(SqlDialect::MySql).ends_with("FOR UPDATE SKIP LOCKED"));
        assert!(!claim_select_sql(SqlDialect::Sqlite).contains("FOR UPDATE"));
        assert!(claim_select_sql(SqlDialect::Sqlite).contains("LIMIT ?"));
        assert!(claim_update_sql(SqlDialect::Postgres).contains("$1"));
        assert!(claim_update_sql(SqlDialect::Postgres).contains("$2"));
        assert!(
            claim_update_sql(SqlDialect::Sqlite)
                .contains("wake_at <= CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)")
        );
        // Why: the recovery claim is system-wide, so it must not filter a tenant
        // (tenant_id is only selected, never restricted).
        assert!(!claim_select_sql(SqlDialect::Postgres).contains("tenant_id IS NULL"));
        assert!(!claim_select_sql(SqlDialect::Postgres).contains("tenant_id ="));
        assert!(!claim_update_sql(SqlDialect::Postgres).contains("tenant_id"));
        assert!(claim_lease_update_sql(SqlDialect::Postgres, None).contains("$3"));
        assert!(claim_lease_update_sql(SqlDialect::Postgres, None).contains("tenant_id IS NULL"));
        assert!(
            claim_lease_update_sql(SqlDialect::Postgres, Some("acme")).contains("tenant_id = $4")
        );
        assert!(claim_lease_update_sql(SqlDialect::Sqlite, None).contains(
            "leased_until <= CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)"
        ));
        assert!(
            renew_lease_sql(SqlDialect::Postgres, None)
                .contains("leased_until > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT")
        );
        assert!(renew_lease_sql(SqlDialect::Postgres, Some("acme")).contains("tenant_id = $4"));
        assert!(update_sql(SqlDialect::Sqlite, None).contains("lease_token = NULL"));
        assert!(update_sql(SqlDialect::Sqlite, Some("acme")).ends_with("tenant_id = ?"));
        assert!(update_sql(SqlDialect::Postgres, None).contains("leased_until = NULL"));
    }

    #[tokio::test]
    async fn sqlite_round_trip_through_the_store_contract() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let migrations = migrator(SqlDialect::Sqlite);
        migrations
            .run_pending(backend.as_ref())
            .await
            .expect("schema");
        migrations
            .run_pending(backend.as_ref())
            .await
            .expect("schema is idempotent");
        let store = SqlWorkflowStore::new(backend);

        let id = RunId::from("run-1");
        store
            .create(NewRun {
                id: id.clone(),
                name: "test".to_string(),
                input: b"7".to_vec(),
                created_at: at(1_000),
            })
            .await
            .expect("create");

        let record = store.load(&id).await.expect("load").expect("exists");
        assert_eq!(record.status, RunStatus::Pending);
        assert!(record.entries.is_empty());

        store
            .commit(
                &id,
                Commit {
                    entries: vec![Entry::sleep(1, at(2_000))],
                    status: RunStatus::Sleeping,
                    wake_at: Some(at(2_000)),
                    output: None,
                    error: None,
                    lease_token: None,
                    updated_at: at(1_100),
                },
            )
            .await
            .expect("commit");

        let record = store.load(&id).await.expect("load").expect("exists");
        assert_eq!(record.status, RunStatus::Sleeping);
        assert_eq!(record.wake_at, Some(at(2_000)));
        assert_eq!(record.entries.len(), 1);
        assert_eq!(record.entries[0].key(), "sleep:1");
        assert_eq!(record.updated_at, at(1_100));
    }

    #[tokio::test]
    async fn sqlite_commit_appends_entries_and_rejects_unknown_runs() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");

        let id = RunId::from("run-append");
        store
            .create(NewRun {
                id: id.clone(),
                name: "test".to_string(),
                input: b"1".to_vec(),
                created_at: at(10),
            })
            .await
            .expect("create");

        for (index, at_secs) in [(1u32, 20i64), (2, 30)] {
            store
                .commit(
                    &id,
                    Commit {
                        entries: vec![Entry::sleep(index, at(at_secs))],
                        status: RunStatus::Sleeping,
                        wake_at: Some(at(at_secs)),
                        output: None,
                        error: None,
                        lease_token: None,
                        updated_at: at(at_secs),
                    },
                )
                .await
                .expect("commit");
        }

        let record = store.load(&id).await.expect("load").expect("exists");
        assert_eq!(
            record.entries.iter().map(Entry::key).collect::<Vec<_>>(),
            ["sleep:1", "sleep:2"]
        );

        let err = store
            .commit(
                &RunId::from("missing"),
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: None,
                    updated_at: at(40),
                },
            )
            .await
            .expect_err("unknown run");
        assert!(matches!(err, StoreError::NotFound(_)));

        // The in-memory store is a separate implementation; keep it in this
        // test module so both stores are covered by the same file.
        assert!(InMemoryStore::new().is_empty());
    }

    async fn set_status(
        store: &SqlWorkflowStore<rume_data::persistence::SqliteBackend>,
        id: &str,
        status: RunStatus,
        wake_at: Option<i64>,
        error: Option<&str>,
        updated: i64,
    ) {
        store
            .commit(
                &RunId::from(id),
                Commit {
                    entries: Vec::new(),
                    status,
                    wake_at: wake_at.map(at),
                    output: None,
                    error: error.map(str::to_string),
                    lease_token: None,
                    updated_at: at(updated),
                },
            )
            .await
            .expect("commit");
    }

    #[tokio::test]
    async fn sqlite_admin_operations_round_trip() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");

        for (id, name, created) in [
            ("a", "alpha", 100),
            ("b", "beta", 200),
            ("c", "alpha", 300),
            ("d", "alpha", 400),
        ] {
            store
                .create(NewRun {
                    id: RunId::from(id),
                    name: name.to_string(),
                    input: b"input".to_vec(),
                    created_at: at(created),
                })
                .await
                .expect("create");
        }
        set_status(&store, "b", RunStatus::Sleeping, Some(500), None, 210).await;
        set_status(&store, "c", RunStatus::Failed, None, Some("boom"), 310).await;
        set_status(&store, "d", RunStatus::Completed, None, None, 410).await;

        let all = store.list(RunFilter::new()).await.expect("list");
        assert_eq!(
            all.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["d", "c", "b", "a"]
        );

        let failed = store
            .list(RunFilter::new().status(RunStatus::Failed))
            .await
            .expect("list");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id.as_str(), "c");

        let alpha = store
            .list(RunFilter::new().name("alpha").limit(2))
            .await
            .expect("list");
        assert_eq!(
            alpha.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["d", "c"]
        );

        assert!(store.overdue(at(499)).await.expect("overdue").is_empty());
        let overdue = store.overdue(at(500)).await.expect("overdue");
        assert_eq!(
            overdue.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["b"]
        );

        assert!(
            store
                .cancel(&RunId::from("b"), Some("tenant closed".into()))
                .await
                .expect("cancel")
        );
        let cancelled = store
            .load(&RunId::from("b"))
            .await
            .expect("load")
            .expect("exists");
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        assert_eq!(cancelled.error.as_deref(), Some("tenant closed"));
        assert!(cancelled.wake_at.is_none());
        assert!(!store.cancel(&RunId::from("b"), None).await.expect("cancel"));
        assert!(!store.cancel(&RunId::from("d"), None).await.expect("cancel"));
        assert!(
            !store
                .cancel(&RunId::from("missing"), None)
                .await
                .expect("cancel")
        );

        assert!(store.retry(&RunId::from("c")).await.expect("retry"));
        let retried = store
            .load(&RunId::from("c"))
            .await
            .expect("load")
            .expect("exists");
        assert_eq!(retried.status, RunStatus::Pending);
        assert!(retried.error.is_none());
        assert!(!store.retry(&RunId::from("c")).await.expect("retry"));
        assert!(!store.retry(&RunId::from("d")).await.expect("retry"));

        assert_eq!(store.prune(at(420)).await.expect("prune"), 1);
        assert!(store.load(&RunId::from("d")).await.expect("load").is_none());
        assert_eq!(
            store.prune(DateTime::<Utc>::MAX_UTC).await.expect("prune"),
            1
        );
        assert!(store.load(&RunId::from("b")).await.expect("load").is_none());
        assert_eq!(store.list(RunFilter::new()).await.expect("list").len(), 2);
    }

    #[tokio::test]
    async fn sqlite_cancel_and_retry_stamp_the_store_clock() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(at(1_000)));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema")
            .with_clock(clock.clone());

        let create = |id: &'static str| NewRun {
            id: RunId::from(id),
            name: "clocked".to_string(),
            input: b"input".to_vec(),
            created_at: at(100),
        };

        store.create(create("cancel-me")).await.expect("create");
        assert!(
            store
                .cancel(&RunId::from("cancel-me"), None)
                .await
                .expect("cancel")
        );
        let cancelled = store
            .load(&RunId::from("cancel-me"))
            .await
            .expect("load")
            .expect("exists");
        assert_eq!(
            cancelled.updated_at,
            at(1_000),
            "cancel must stamp the store clock"
        );

        clock.advance(Duration::from_secs(5));
        store.create(create("retry-me")).await.expect("create");
        set_status(
            &store,
            "retry-me",
            RunStatus::Failed,
            None,
            Some("boom"),
            2_000,
        )
        .await;
        assert!(store.retry(&RunId::from("retry-me")).await.expect("retry"));
        let retried = store
            .load(&RunId::from("retry-me"))
            .await
            .expect("load")
            .expect("exists");
        assert_eq!(
            retried.updated_at,
            at(1_005),
            "retry must stamp the store clock"
        );
    }

    async fn set_lease(
        store: &SqlWorkflowStore<rume_data::persistence::SqliteBackend>,
        id: &str,
        leased_until: i64,
    ) {
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET leased_until = ? WHERE id = ?",
                &[DbValue::from(leased_until), DbValue::from(id)],
            )
            .await
            .expect("seed leased_until");
    }

    #[tokio::test]
    async fn sqlite_claim_due_uses_db_clock_and_recovers_null_wakes_and_expired_leases() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");

        let now = Utc::now().timestamp();
        for (id, created) in [
            ("sleeping", now - 400),
            ("pending-wake", now - 390),
            ("waiting", now - 380),
            ("completed", now - 370),
            ("future", now - 360),
            ("pending-old", now - 350),
            ("pending-new", now - 340),
            ("lease-expired", now - 330),
            ("lease-active", now - 320),
        ] {
            store
                .create(NewRun {
                    id: RunId::from(id),
                    name: "wf".to_string(),
                    input: b"input".to_vec(),
                    created_at: at(created),
                })
                .await
                .expect("create");
        }

        set_status(
            &store,
            "sleeping",
            RunStatus::Sleeping,
            Some(now - 100),
            None,
            now - 100,
        )
        .await;
        set_status(
            &store,
            "pending-wake",
            RunStatus::Pending,
            Some(now - 50),
            None,
            now - 50,
        )
        .await;
        set_status(&store, "waiting", RunStatus::Waiting, None, None, now - 100).await;
        set_status(
            &store,
            "completed",
            RunStatus::Completed,
            Some(now - 200),
            None,
            now - 200,
        )
        .await;
        set_status(
            &store,
            "future",
            RunStatus::Sleeping,
            Some(now + 500),
            None,
            now - 100,
        )
        .await;
        set_status(
            &store,
            "pending-old",
            RunStatus::Pending,
            None,
            None,
            now - 1_000,
        )
        .await;
        set_status(&store, "pending-new", RunStatus::Pending, None, None, now).await;
        set_status(
            &store,
            "lease-expired",
            RunStatus::Sleeping,
            None,
            None,
            now - 100,
        )
        .await;
        set_lease(&store, "lease-expired", (now - 50) * 1000).await;
        set_status(
            &store,
            "lease-active",
            RunStatus::Pending,
            None,
            None,
            now - 100,
        )
        .await;
        set_lease(&store, "lease-active", (now + 500) * 1000).await;

        let lease = Duration::from_secs(60);
        let claimed = store.claim_due(Utc::now(), lease, 20).await.expect("claim");
        let ids: Vec<&str> = claimed.iter().map(|run| run.id.as_str()).collect();
        for expected in ["sleeping", "pending-wake", "pending-old", "lease-expired"] {
            assert!(
                ids.contains(&expected),
                "{expected} must be claimed: {ids:?}"
            );
        }
        for excluded in [
            "waiting",
            "completed",
            "future",
            "pending-new",
            "lease-active",
        ] {
            assert!(
                !ids.contains(&excluded),
                "{excluded} must not be claimed: {ids:?}"
            );
        }

        // The claim pushed every wake time into the future, so a second pass at
        // the same instant finds nothing (no double scheduling).
        assert!(
            store
                .claim_due(Utc::now(), lease, 20)
                .await
                .expect("claim")
                .is_empty()
        );

        // Once the recovery lease expires, the same runs are claimable again.
        // The SQL predicate reads the database clock, so backdate the claimed
        // wake times instead of passing a future caller timestamp.
        for id in ["sleeping", "pending-wake", "pending-old", "lease-expired"] {
            store
                .backend
                .execute_params(
                    "UPDATE rume_workflow_runs SET wake_at = ? WHERE id = ?",
                    &[DbValue::from((now - 1) * 1000), DbValue::from(id)],
                )
                .await
                .expect("expire recovery lease");
        }
        let after = store.claim_due(Utc::now(), lease, 20).await.expect("claim");
        let after_ids: Vec<&str> = after.iter().map(|run| run.id.as_str()).collect();
        for expected in ["sleeping", "pending-wake", "pending-old", "lease-expired"] {
            assert!(
                after_ids.contains(&expected),
                "{expected} must be reclaimed: {after_ids:?}"
            );
        }
    }

    #[tokio::test]
    async fn sqlite_append_entry_is_fenced_by_lease_token_and_expiry() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("append-run");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: b"input".to_vec(),
                created_at: Utc::now(),
            })
            .await
            .expect("create");

        let claimed = store
            .claim_run(&id, Duration::from_secs(30), Utc::now())
            .await
            .expect("claim")
            .expect("claimed");
        let token = claimed.lease_token.expect("lease token");

        store
            .append_entry_scoped(&id, None, &token, Entry::completed_step("a", vec![1]))
            .await
            .expect("append under lease");
        store
            .append_entry_scoped(
                &id,
                None,
                "wrong-token",
                Entry::completed_step("b", vec![2]),
            )
            .await
            .expect_err("wrong lease token must be rejected");

        let rows = store
            .backend
            .fetch_all(
                "SELECT seq, kind, entry_key FROM rume_workflow_entries WHERE run_id = ? ORDER BY seq",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("read entries");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<i64>("seq").unwrap(), 1);
        assert_eq!(rows[0].get::<String>("kind").unwrap(), "step");
        assert_eq!(rows[0].get::<String>("entry_key").unwrap(), "step:a");

        // An expired lease can never append, even with the right token.
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET leased_until = ? WHERE id = ?",
                &[DbValue::from(1_i64), DbValue::from(id.as_str())],
            )
            .await
            .expect("expire lease");
        store
            .append_entry_scoped(&id, None, &token, Entry::completed_step("c", vec![3]))
            .await
            .expect_err("expired lease must be rejected");
    }

    #[tokio::test]
    async fn sqlite_prune_removes_the_normalized_journal() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("prune-run");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: Vec::new(),
                created_at: at(1_000),
            })
            .await
            .expect("create");
        let claimed = store
            .claim_run(&id, Duration::from_secs(30), at(1_001))
            .await
            .expect("claim")
            .expect("claimed");
        let token = claimed.lease_token.expect("lease token");
        store
            .append_entry_scoped(&id, None, &token, Entry::completed_step("a", vec![1]))
            .await
            .expect("append");
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET status = 'completed', updated_at = ? WHERE id = ?",
                &[DbValue::from(1_500_i64), DbValue::from(id.as_str())],
            )
            .await
            .expect("complete");

        let pruned = store.prune(at(10_000)).await.expect("prune");
        assert_eq!(pruned, 1);
        let journal_rows = store
            .backend
            .fetch_all(
                "SELECT seq FROM rume_workflow_entries WHERE run_id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("read journal");
        assert!(
            journal_rows.is_empty(),
            "pruning a run must delete its journal rows"
        );
    }

    #[tokio::test]
    async fn sqlite_deleting_a_run_cascades_to_its_normalized_journal() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("cascade-run");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: Vec::new(),
                created_at: at(1_000),
            })
            .await
            .expect("create");
        let claimed = store
            .claim_run(&id, Duration::from_secs(30), at(1_001))
            .await
            .expect("claim")
            .expect("claimed");
        let token = claimed.lease_token.expect("lease token");
        store
            .append_entry_scoped(&id, None, &token, Entry::completed_step("a", vec![1]))
            .await
            .expect("append");

        store
            .backend
            .execute_params(
                "DELETE FROM rume_workflow_runs WHERE id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("delete run");

        let journal_rows = store
            .backend
            .fetch_all(
                "SELECT seq FROM rume_workflow_entries WHERE run_id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("read journal");
        assert!(
            journal_rows.is_empty(),
            "deleting a run must cascade to its journal rows"
        );
    }

    #[tokio::test]
    async fn sqlite_retry_clears_the_normalized_journal() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("retry-run");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: Vec::new(),
                created_at: at(1_000),
            })
            .await
            .expect("create");
        let claimed = store
            .claim_run(&id, Duration::from_secs(30), at(1_001))
            .await
            .expect("claim")
            .expect("claimed");
        let token = claimed.lease_token.expect("lease token");
        store
            .append_entry_scoped(&id, None, &token, Entry::completed_step("a", vec![1]))
            .await
            .expect("append a");
        store
            .append_entry_scoped(&id, None, &token, Entry::failed_step("b", "boom"))
            .await
            .expect("append b");
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET status = 'failed', error = 'boom' WHERE id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("mark failed");

        assert!(store.retry(&id).await.expect("retry"));

        let loaded = store.load(&id).await.expect("load").expect("exists");
        assert_eq!(
            loaded.entries.iter().map(Entry::key).collect::<Vec<_>>(),
            vec!["step:a"],
            "the failed tail must not come back from the journal"
        );
        let journal_rows = store
            .backend
            .fetch_all(
                "SELECT seq FROM rume_workflow_entries WHERE run_id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("read journal");
        assert!(
            journal_rows.is_empty(),
            "retry rewrites the entries column and clears the journal"
        );
    }

    #[tokio::test]
    async fn sqlite_load_list_and_overdue_merge_the_normalized_journal() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("journal-run");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: Vec::new(),
                created_at: at(1_000),
            })
            .await
            .expect("create");

        let claimed = store
            .claim_run(&id, Duration::from_secs(30), at(1_001))
            .await
            .expect("claim")
            .expect("claimed");
        let token = claimed.lease_token.expect("lease token");
        store
            .append_entry_scoped(&id, None, &token, Entry::completed_step("a", vec![1]))
            .await
            .expect("append under lease");

        // The run row's entries column is empty; only the journal has the step.
        let loaded = store.load(&id).await.expect("load").expect("exists");
        assert_eq!(
            loaded.entries.iter().map(Entry::key).collect::<Vec<_>>(),
            vec!["step:a"],
            "load must merge rume_workflow_entries"
        );

        let listed = store
            .list(RunFilter {
                status: None,
                name: None,
                limit: None,
            })
            .await
            .expect("list");
        let listed = listed
            .iter()
            .find(|record| record.id == id)
            .expect("listed");
        assert_eq!(listed.entries.len(), 1, "list must merge the journal");

        // Make the run due, then check the overdue scan as well.
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET status = 'sleeping', wake_at = ? WHERE id = ?",
                &[DbValue::from(500_i64), DbValue::from(id.as_str())],
            )
            .await
            .expect("mark due");
        let overdue = store.overdue(at(2_000)).await.expect("overdue");
        let overdue = overdue
            .iter()
            .find(|record| record.id == id)
            .expect("overdue");
        assert_eq!(overdue.entries.len(), 1, "overdue must merge the journal");
    }

    #[tokio::test]
    async fn sqlite_corrupt_timestamps_fail_closed_instead_of_reading_as_unleased() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("corrupt-ts");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: b"input".to_vec(),
                created_at: Utc::now(),
            })
            .await
            .expect("create");

        for column in ["wake_at", "leased_until"] {
            store
                .backend
                .execute_params(
                    &format!(
                        "UPDATE rume_workflow_runs SET wake_at = NULL, leased_until = NULL, {column} = ? WHERE id = ?"
                    ),
                    &[DbValue::from(i64::MAX), DbValue::from(id.as_str())],
                )
                .await
                .expect("corrupt timestamp");
            let err = store
                .load(&id)
                .await
                .expect_err("corrupt timestamp must fail");
            assert!(matches!(err, StoreError::Backend(_)), "{column}: {err:?}");
        }
    }

    #[tokio::test]
    async fn sqlite_lease_operations_use_the_database_clock() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("db-clock");
        store
            .create(NewRun {
                id: id.clone(),
                name: "wf".to_string(),
                input: b"input".to_vec(),
                created_at: Utc::now(),
            })
            .await
            .expect("create");

        let lease = Duration::from_secs(60);
        // A wildly skewed caller clock must not decide the lease deadline.
        let claimed = store
            .claim_run(&id, lease, DateTime::<Utc>::MAX_UTC)
            .await
            .expect("claim")
            .expect("claimed");
        let leased_until = claimed.leased_until.expect("leased");
        assert!(
            (Utc::now() - leased_until).num_seconds().abs() < 120,
            "leased_until must come from the database clock: {leased_until}"
        );
        let token = claimed.lease_token.expect("token");

        // The caller saying the lease expired does not free it early.
        assert!(
            store
                .claim_run(&id, lease, DateTime::<Utc>::MAX_UTC)
                .await
                .expect("claim")
                .is_none(),
            "database clock still holds the lease"
        );

        // Renewal succeeds against the database clock even with a skewed caller.
        assert!(
            store
                .renew_lease(&id, &token, lease, DateTime::<Utc>::MAX_UTC)
                .await
                .expect("renew")
        );

        // A terminal run rejects the commit even while its lease is valid.
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET status = 'completed' WHERE id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("terminal status");
        let err = store
            .commit(
                &id,
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: Some(token.clone()),
                    updated_at: Utc::now(),
                },
            )
            .await
            .expect_err("terminal run must not commit");
        assert_eq!(err, StoreError::LeaseLost(id.clone()));
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET status = 'pending' WHERE id = ?",
                &[DbValue::from(id.as_str())],
            )
            .await
            .expect("restore status");

        // Expire the lease in the database: renew and commit must both fence.
        store
            .backend
            .execute_params(
                "UPDATE rume_workflow_runs SET leased_until = ? WHERE id = ?",
                &[DbValue::from(0_i64), DbValue::from(id.as_str())],
            )
            .await
            .expect("expire");
        assert!(
            !store
                .renew_lease(&id, &token, lease, Utc::now())
                .await
                .expect("renew expired")
        );
        let err = store
            .commit(
                &id,
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: Some(token),
                    updated_at: Utc::now(),
                },
            )
            .await
            .expect_err("expired lease must not commit");
        assert_eq!(err, StoreError::LeaseLost(id));
    }

    #[tokio::test]
    async fn sqlite_tenant_scoped_runs_are_isolated() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::from_migrated(backend)
            .await
            .expect("schema");
        let id = RunId::from("tenant-run");

        store
            .create_for_tenant(
                NewRun {
                    id: id.clone(),
                    name: "wf".to_string(),
                    input: b"{}".to_vec(),
                    created_at: at(100),
                },
                "tenant-a",
            )
            .await
            .expect("create for tenant");

        // The owning tenant sees the run; every other view does not.
        assert!(
            store
                .load_for_tenant(&id, "tenant-a")
                .await
                .expect("load a")
                .is_some()
        );
        assert!(
            store
                .load_for_tenant(&id, "tenant-b")
                .await
                .expect("load b")
                .is_none()
        );
        assert!(store.load(&id).await.expect("unscoped load").is_none());

        // No cross-tenant mutation: tenant B cannot cancel or claim tenant A's run.
        assert!(
            !store
                .cancel_for_tenant(&id, "tenant-b", Some("nope".into()))
                .await
                .expect("cancel b")
        );
        assert!(
            store
                .claim_run_for_tenant(&id, "tenant-b", Duration::from_secs(30), at(200))
                .await
                .expect("claim b")
                .is_none()
        );

        let claimed = store
            .claim_run_for_tenant(&id, "tenant-a", Duration::from_secs(30), at(200))
            .await
            .expect("claim a")
            .expect("claimed");
        let token = claimed.lease_token.clone().expect("token");

        assert!(
            !store
                .renew_lease_for_tenant(&id, "tenant-b", &token, Duration::from_secs(30), at(210))
                .await
                .expect("renew b")
        );
        assert!(
            store
                .renew_lease_for_tenant(&id, "tenant-a", &token, Duration::from_secs(30), at(210))
                .await
                .expect("renew a")
        );

        let err = store
            .commit_for_tenant(
                &id,
                "tenant-b",
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: Some(token.clone()),
                    updated_at: at(220),
                },
            )
            .await
            .expect_err("commit b");
        assert!(matches!(err, StoreError::NotFound(_)));

        store
            .commit_for_tenant(
                &id,
                "tenant-a",
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: Some(token),
                    updated_at: at(220),
                },
            )
            .await
            .expect("commit a");

        // Listings are tenant-scoped too.
        assert_eq!(
            store
                .list_for_tenant(RunFilter::new(), "tenant-a")
                .await
                .expect("list a")
                .len(),
            1
        );
        assert!(
            store
                .list_for_tenant(RunFilter::new(), "tenant-b")
                .await
                .expect("list b")
                .is_empty()
        );
        assert!(store.list(RunFilter::new()).await.expect("list").is_empty());

        // A second run proves only its owner can cancel it.
        let cancel_id = RunId::from("tenant-cancel");
        store
            .create_for_tenant(
                NewRun {
                    id: cancel_id.clone(),
                    name: "wf".to_string(),
                    input: b"{}".to_vec(),
                    created_at: at(300),
                },
                "tenant-a",
            )
            .await
            .expect("create for cancel");
        assert!(
            !store
                .cancel_for_tenant(&cancel_id, "tenant-b", None)
                .await
                .expect("cancel b")
        );
        assert!(
            store
                .cancel_for_tenant(&cancel_id, "tenant-a", Some("done".into()))
                .await
                .expect("cancel a")
        );

        // Maintenance helpers are tenant-scoped too: retry, overdue, prune.
        let retry_id = RunId::from("tenant-retry");
        store
            .create_for_tenant(
                NewRun {
                    id: retry_id.clone(),
                    name: "wf".to_string(),
                    input: b"{}".to_vec(),
                    created_at: at(400),
                },
                "tenant-a",
            )
            .await
            .expect("create for retry");
        store
            .commit_for_tenant(
                &retry_id,
                "tenant-a",
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Failed,
                    wake_at: None,
                    output: None,
                    error: Some("boom".into()),
                    lease_token: None,
                    updated_at: at(410),
                },
            )
            .await
            .expect("commit failed");
        assert!(
            !store
                .retry_for_tenant(&retry_id, "tenant-b")
                .await
                .expect("retry b")
        );
        assert!(
            store
                .retry_for_tenant(&retry_id, "tenant-a")
                .await
                .expect("retry a")
        );
        assert_eq!(
            store
                .load_for_tenant(&retry_id, "tenant-a")
                .await
                .expect("load retry")
                .expect("exists")
                .status,
            RunStatus::Pending
        );

        let due_id = RunId::from("tenant-due");
        store
            .create_for_tenant(
                NewRun {
                    id: due_id.clone(),
                    name: "wf".to_string(),
                    input: b"{}".to_vec(),
                    created_at: at(500),
                },
                "tenant-b",
            )
            .await
            .expect("create due");
        store
            .commit_for_tenant(
                &due_id,
                "tenant-b",
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Sleeping,
                    wake_at: Some(at(520)),
                    output: None,
                    error: None,
                    lease_token: None,
                    updated_at: at(510),
                },
            )
            .await
            .expect("commit sleeping");
        assert!(
            store
                .overdue_for_tenant(at(600), "tenant-a")
                .await
                .expect("overdue a")
                .is_empty()
        );
        let overdue = store
            .overdue_for_tenant(at(600), "tenant-b")
            .await
            .expect("overdue b");
        assert_eq!(
            overdue.iter().map(|run| run.id.clone()).collect::<Vec<_>>(),
            vec![due_id.clone()]
        );
        assert!(
            store
                .overdue(at(600))
                .await
                .expect("unscoped overdue")
                .is_empty()
        );

        // `id` is completed at 220; nothing else of tenant-a is terminal yet.
        assert_eq!(
            store
                .prune_for_tenant(at(300), "tenant-b")
                .await
                .expect("prune b"),
            0
        );
        assert_eq!(
            store
                .prune_for_tenant(at(300), "tenant-a")
                .await
                .expect("prune a"),
            1
        );
        assert!(
            store
                .load_for_tenant(&id, "tenant-a")
                .await
                .expect("load after prune")
                .is_none()
        );
        assert!(
            store
                .load_for_tenant(&due_id, "tenant-b")
                .await
                .expect("due survives")
                .is_some()
        );
    }
}
