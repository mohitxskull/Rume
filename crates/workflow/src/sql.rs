//! SQL-backed workflow store.
//!
//! Uses [`rume_data::persistence::DatabaseBackend`] so SQLite, PostgreSQL, and
//! MySQL share one implementation. Journal commits run in a transaction with a
//! row lock (or SQLite's `BEGIN IMMEDIATE`) so two advances cannot lose entries.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use rume_data::persistence::{
    DatabaseBackend, DatabaseTransaction, DbRow, DbValue, Migration, Migrator, PersistenceError,
};

use crate::entry::Entry;
use crate::store::{BoxFuture, Commit, NewRun, RunId, RunRecord, RunStatus, Store, StoreError};

/// Migration ID for the workflow journal schema.
pub const WORKFLOW_MIGRATION_ID: &str = "20261203_001_rume_workflow_runs";

/// Migration registry for the workflow tables, selected by dialect.
pub fn migrator(dialect: &str) -> Migrator {
    Migrator::new().add_migration(
        Migration::from_sql(
            WORKFLOW_MIGRATION_ID,
            "Initialize Rume workflow runs",
            schema_sql(dialect),
        )
        .with_down("DROP TABLE IF EXISTS rume_workflow_runs;"),
    )
}

fn schema_sql(dialect: &str) -> &'static str {
    match dialect {
        "postgres" => {
            r#"CREATE TABLE IF NOT EXISTS rume_workflow_runs (
  id VARCHAR(64) PRIMARY KEY,
  name VARCHAR(255) NOT NULL,
  input BYTEA NOT NULL,
  status VARCHAR(32) NOT NULL,
  entries TEXT NOT NULL,
  output BYTEA NULL,
  error TEXT NULL,
  wake_at BIGINT NULL,
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_status_wake ON rume_workflow_runs (status, wake_at);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_name ON rume_workflow_runs (name);"#
        }
        "mysql" => {
            r#"CREATE TABLE IF NOT EXISTS rume_workflow_runs (
  id VARCHAR(64) PRIMARY KEY,
  name VARCHAR(255) NOT NULL,
  input LONGBLOB NOT NULL,
  status VARCHAR(32) NOT NULL,
  entries LONGTEXT NOT NULL,
  output LONGBLOB NULL,
  error TEXT NULL,
  wake_at BIGINT NULL,
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  INDEX idx_rume_workflow_runs_status_wake (status, wake_at),
  INDEX idx_rume_workflow_runs_name (name)
);"#
        }
        _ => {
            r#"CREATE TABLE IF NOT EXISTS rume_workflow_runs (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  input BLOB NOT NULL,
  status TEXT NOT NULL,
  entries TEXT NOT NULL,
  output BLOB NULL,
  error TEXT NULL,
  wake_at INTEGER NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_status_wake ON rume_workflow_runs (status, wake_at);
CREATE INDEX IF NOT EXISTS idx_rume_workflow_runs_name ON rume_workflow_runs (name);"#
        }
    }
}

const COLUMNS: &str =
    "id, name, input, status, entries, output, error, wake_at, created_at, updated_at";

fn insert_sql(dialect: &str) -> &'static str {
    match dialect {
        "postgres" => {
            "INSERT INTO rume_workflow_runs (id, name, input, status, entries, output, error, wake_at, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"
        }
        _ => {
            "INSERT INTO rume_workflow_runs (id, name, input, status, entries, output, error, wake_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
        }
    }
}

fn select_sql(dialect: &str) -> String {
    match dialect {
        "postgres" => format!("SELECT {COLUMNS} FROM rume_workflow_runs WHERE id = $1"),
        _ => format!("SELECT {COLUMNS} FROM rume_workflow_runs WHERE id = ?"),
    }
}

fn select_entries_for_update_sql(dialect: &str) -> &'static str {
    match dialect {
        "postgres" => "SELECT entries FROM rume_workflow_runs WHERE id = $1 FOR UPDATE",
        "mysql" => "SELECT entries FROM rume_workflow_runs WHERE id = ? FOR UPDATE",
        _ => "SELECT entries FROM rume_workflow_runs WHERE id = ?",
    }
}

fn update_sql(dialect: &str) -> &'static str {
    match dialect {
        "postgres" => {
            "UPDATE rume_workflow_runs SET entries = $1, status = $2, wake_at = $3, output = $4, error = $5, updated_at = $6 WHERE id = $7"
        }
        _ => {
            "UPDATE rume_workflow_runs SET entries = ?, status = ?, wake_at = ?, output = ?, error = ?, updated_at = ? WHERE id = ?"
        }
    }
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
    let wake_at = row
        .get::<Option<i64>>("wake_at")
        .map_err(persistence_error)?
        .and_then(DateTime::from_timestamp_millis);
    let created_at = from_millis(row.get::<i64>("created_at").map_err(persistence_error)?)?;
    let updated_at = from_millis(row.get::<i64>("updated_at").map_err(persistence_error)?)?;

    Ok(RunRecord {
        id: RunId::from(id),
        name,
        input,
        status,
        entries,
        output,
        error,
        wake_at,
        created_at,
        updated_at,
    })
}

/// SQL-backed [`Store`] for any [`DatabaseBackend`].
#[derive(Debug, Clone)]
pub struct SqlWorkflowStore<B: DatabaseBackend> {
    backend: Arc<B>,
}

impl<B: DatabaseBackend> SqlWorkflowStore<B> {
    /// Creates a store over `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }

    /// Returns the backing database.
    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    /// Applies the workflow schema through the Rume migration ledger.
    ///
    /// Idempotent; safe to call at boot.
    pub async fn ensure_schema(&self) -> Result<(), StoreError> {
        migrator(self.backend.dialect())
            .run_pending(self.backend.as_ref())
            .await
            .map_err(persistence_error)?;
        Ok(())
    }
}

impl<B: DatabaseBackend> Store for SqlWorkflowStore<B> {
    fn create(&self, run: NewRun) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let created_ms = run.created_at.timestamp_millis();
            let params = [
                DbValue::Text(run.id.as_str().to_string()),
                DbValue::Text(run.name),
                DbValue::Bytes(run.input),
                DbValue::Text(RunStatus::Pending.as_str().to_string()),
                DbValue::Text("[]".to_string()),
                DbValue::Null,
                DbValue::Null,
                DbValue::Null,
                DbValue::Int(created_ms),
                DbValue::Int(created_ms),
            ];

            self.backend
                .execute_params(insert_sql(self.backend.dialect()), &params)
                .await
                .map_err(persistence_error)?;
            Ok(())
        })
    }

    fn load(&self, id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        Box::pin(async move {
            let row = self
                .backend
                .fetch_optional(
                    &select_sql(self.backend.dialect()),
                    &[DbValue::Text(id.as_str().to_string())],
                )
                .await
                .map_err(persistence_error)?;

            row.map(row_to_record).transpose()
        })
    }

    fn commit(&self, id: &RunId, commit: Commit) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let tx = self
                .backend
                .begin_immediate_transaction()
                .await
                .map_err(persistence_error)?;

            let row = match tx
                .fetch_optional(
                    select_entries_for_update_sql(dialect),
                    &[DbValue::Text(id.as_str().to_string())],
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
                return Err(StoreError::NotFound(id));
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

            let params = [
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

            if let Err(err) = tx.execute_params(update_sql(dialect), &params).await {
                let _ = tx.rollback().await;
                return Err(persistence_error(err));
            }

            tx.commit().await.map_err(persistence_error)
        })
    }
}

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
        assert!(schema_sql("postgres").contains("BYTEA"));
        assert!(schema_sql("mysql").contains("LONGBLOB"));
        assert!(schema_sql("sqlite").contains("BLOB"));
        assert!(schema_sql("postgres").contains("CREATE INDEX IF NOT EXISTS"));

        assert!(insert_sql("postgres").contains("$10"));
        assert!(insert_sql("sqlite").contains('?'));
        assert!(!insert_sql("mysql").contains('$'));

        assert!(select_entries_for_update_sql("postgres").contains("FOR UPDATE"));
        assert!(select_entries_for_update_sql("mysql").contains("FOR UPDATE"));
        assert!(!select_entries_for_update_sql("sqlite").contains("FOR UPDATE"));

        assert!(update_sql("postgres").contains("$7"));
        assert!(update_sql("sqlite").ends_with("WHERE id = ?"));
    }

    #[tokio::test]
    async fn sqlite_round_trip_through_the_store_contract() {
        use rume_data::persistence::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
        let store = SqlWorkflowStore::new(backend);

        store.ensure_schema().await.expect("schema");
        store.ensure_schema().await.expect("schema is idempotent");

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
        let store = SqlWorkflowStore::new(backend);
        store.ensure_schema().await.expect("schema");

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
}
