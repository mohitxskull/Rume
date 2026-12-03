//! Workflow persistence contract and an in-memory implementation.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::entry::Entry;

/// Pinned boxed future used by store and workflow contracts.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stable workflow run identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(String);

impl RunId {
    /// Generates a random UUID v4 run ID.
    pub fn generate() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    /// Returns the ID as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for RunId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for RunId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// Lifecycle status of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Created but never advanced.
    Pending,
    /// An advance is executing.
    Running,
    /// Waiting for a sleep wake time.
    Sleeping,
    /// Waiting for an external resume.
    Waiting,
    /// Finished successfully.
    Completed,
    /// Finished with an error.
    Failed,
    /// Cancelled by an operator.
    Cancelled,
}

impl RunStatus {
    /// Whether no further advance is expected.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Stable lowercase name used by SQL stores.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Sleeping => "sleeping",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses a stored status.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "sleeping" => Some(Self::Sleeping),
            "waiting" => Some(Self::Waiting),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// A run to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    /// Run ID.
    pub id: RunId,
    /// Workflow name.
    pub name: String,
    /// Serialized workflow input.
    pub input: Vec<u8>,
    /// Creation time.
    pub created_at: DateTime<Utc>,
}

/// Persisted run state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    /// Run ID.
    pub id: RunId,
    /// Workflow name.
    pub name: String,
    /// Serialized workflow input.
    pub input: Vec<u8>,
    /// Current status.
    pub status: RunStatus,
    /// Journal entries in execution order.
    pub entries: Vec<Entry>,
    /// Serialized workflow output when completed.
    pub output: Option<Vec<u8>>,
    /// Rendered failure when failed.
    pub error: Option<String>,
    /// Next wake time when sleeping.
    pub wake_at: Option<DateTime<Utc>>,
    /// Creation time.
    pub created_at: DateTime<Utc>,
    /// Last mutation time.
    pub updated_at: DateTime<Utc>,
}

/// Atomic mutation applied at the end of an advance.
#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    /// New journal entries from this advance.
    pub entries: Vec<Entry>,
    /// Resulting status.
    pub status: RunStatus,
    /// Wake time for a sleeping run.
    pub wake_at: Option<DateTime<Utc>>,
    /// Serialized output for a completed run.
    pub output: Option<Vec<u8>>,
    /// Rendered error for a failed run.
    pub error: Option<String>,
    /// Mutation time.
    pub updated_at: DateTime<Utc>,
}

/// Store failures.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The run does not exist.
    #[error("workflow run '{0}' not found")]
    NotFound(RunId),
    /// The in-process lock was poisoned.
    #[error("workflow store lock poisoned")]
    Poisoned,
    /// A backend-specific failure.
    #[error("workflow store backend error: {0}")]
    Backend(String),
}

/// Persists workflow runs and their journals.
pub trait Store: Send + Sync + 'static {
    /// Creates a run.
    fn create(&self, run: NewRun) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Loads a run by ID.
    fn load(&self, id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>>;

    /// Atomically appends entries and applies the resulting status/output.
    fn commit(&self, id: &RunId, commit: Commit) -> BoxFuture<'_, Result<(), StoreError>>;
}

/// In-memory store for tests and local tooling.
///
/// It is process-local and loses state on restart; it is never the production
/// default.
#[derive(Debug, Clone, Default)]
pub struct InMemoryStore {
    runs: Arc<RwLock<BTreeMap<RunId, RunRecord>>>,
}

impl InMemoryStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a snapshot of a run.
    pub fn record(&self, id: &RunId) -> Option<RunRecord> {
        self.runs
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .cloned()
    }

    /// Number of stored runs.
    pub fn len(&self) -> usize {
        self.runs
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Store for InMemoryStore {
    fn create(&self, run: NewRun) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let mut runs = self
                .runs
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            if runs.contains_key(&run.id) {
                return Err(StoreError::Backend(format!(
                    "workflow run '{}' already exists",
                    run.id
                )));
            }
            runs.insert(
                run.id.clone(),
                RunRecord {
                    id: run.id,
                    name: run.name,
                    input: run.input,
                    status: RunStatus::Pending,
                    entries: Vec::new(),
                    output: None,
                    error: None,
                    wake_at: None,
                    created_at: run.created_at,
                    updated_at: run.created_at,
                },
            );
            Ok(())
        })
    }

    fn load(&self, id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        Box::pin(async move {
            Ok(self
                .runs
                .read()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(&id)
                .cloned())
        })
    }

    fn commit(&self, id: &RunId, commit: Commit) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        Box::pin(async move {
            let mut runs = self
                .runs
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            let run = runs
                .get_mut(&id)
                .ok_or_else(|| StoreError::NotFound(id.clone()))?;

            run.entries.extend(commit.entries);
            run.status = commit.status;
            run.wake_at = commit.wake_at;
            run.output = commit.output;
            run.error = commit.error;
            run.updated_at = commit.updated_at;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::entry::Entry;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().expect("instant")
    }

    #[tokio::test]
    async fn create_load_and_commit_round_trip() {
        let store = InMemoryStore::new();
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

        let record = store.record(&id).expect("record");
        assert_eq!(record.status, RunStatus::Sleeping);
        assert_eq!(record.wake_at, Some(at(2_000)));
        assert_eq!(record.entries.len(), 1);
        assert_eq!(record.updated_at, at(1_100));
    }

    #[tokio::test]
    async fn committing_an_unknown_run_fails() {
        let store = InMemoryStore::new();
        let err = store
            .commit(
                &RunId::from("missing"),
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    updated_at: at(1),
                },
            )
            .await
            .expect_err("must fail");
        assert!(matches!(err, StoreError::NotFound(_)));
    }
}
