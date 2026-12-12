//! Workflow persistence contract and an in-memory implementation.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::entry::{Entry, StepStatus};

/// Pinned boxed future used by store and workflow contracts.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stable workflow run identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(String);

impl RunId {
    /// Generates a random UUID v4 run ID.
    pub fn generate() -> Self {
        Self(rume_foundation::id::uuid_v4().to_string())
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
    /// Owning tenant, or `None` for the single-tenant/default namespace.
    pub tenant_id: Option<String>,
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
    /// Fencing token held by the advance that currently owns the run.
    pub lease_token: Option<String>,
    /// When the current lease expires and another advance may claim the run.
    pub leased_until: Option<DateTime<Utc>>,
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
    /// Fencing token from [`Store::claim_run`].
    ///
    /// A commit is accepted only when this matches the run's current lease
    /// token (both `None` for an unleased run); a successful commit releases
    /// the lease.
    pub lease_token: Option<String>,
    /// Mutation time.
    pub updated_at: DateTime<Utc>,
}

/// Filter applied by [`Store::list`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFilter {
    /// Only return runs with this status.
    pub status: Option<RunStatus>,
    /// Only return runs of this workflow name.
    pub name: Option<String>,
    /// Maximum number of runs to return.
    pub limit: Option<usize>,
}

impl RunFilter {
    /// Creates an empty filter (all runs, no limit).
    pub fn new() -> Self {
        Self::default()
    }

    /// Restricts the result to `status`.
    pub fn status(mut self, status: RunStatus) -> Self {
        self.status = Some(status);
        self
    }

    /// Restricts the result to runs of `name`.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Caps the number of returned runs.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// Store failures.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// The run does not exist.
    #[error("workflow run '{0}' not found")]
    NotFound(RunId),
    /// The operation requires an explicit tenant.
    #[error("workflow operation requires an explicit tenant")]
    TenantRequired,
    /// The commit's lease token no longer matches the run's lease.
    #[error("workflow run '{0}' lease lost")]
    LeaseLost(RunId),
    /// The in-process lock was poisoned.
    #[error("workflow store lock poisoned")]
    Poisoned,
    /// A backend-specific failure.
    #[error("workflow store backend error: {0}")]
    Backend(String),
}

/// Persists workflow runs and their journals.
///
/// # Tenancy
///
/// Unscoped methods only see rows with `tenant_id IS NULL` (the single-tenant
/// contract). The `*_for_tenant` methods scope every operation to one tenant;
/// their default implementations fail closed with [`StoreError::TenantRequired`].
pub trait Store: Send + Sync + 'static {
    /// Creates a run.
    fn create(&self, run: NewRun) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Creates a run inside an existing database transaction.
    ///
    /// Used by [`Engine::start_tx`](crate::Engine::start_tx) so a workflow run
    /// commits or rolls back with the caller's other writes. Stores without
    /// SQL transaction support fail with a backend error.
    fn create_in_tx<'a>(
        &'a self,
        tx: &'a mut dyn rume_data::persistence::DatabaseTransaction,
        run: NewRun,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        let _ = (tx, run);
        Box::pin(async {
            Err(StoreError::Backend(
                "store does not support external transactions".to_string(),
            ))
        })
    }

    /// Loads a run by ID.
    fn load(&self, id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>>;

    /// Atomically claims a run for one advance.
    ///
    /// Returns the record only when the run is non-terminal and unleased (or
    /// its lease expired at `now`), stamping it with a fresh random lease token
    /// and `leased_until = now + lease`. Returns `None` when the run is
    /// missing, terminal, or still leased by another advance.
    fn claim_run(
        &self,
        id: &RunId,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>>;

    /// Extends the lease held by `token` until `now + lease`.
    ///
    /// Returns `false` when the run is gone, `token` no longer matches, or the
    /// lease already expired at `now` (another advance may have reclaimed it).
    /// A `false` result means in-flight work must be cancelled.
    fn renew_lease(
        &self,
        id: &RunId,
        token: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<bool, StoreError>>;

    /// Atomically appends entries and applies the resulting status/output.
    ///
    /// Rejects a stale lease token (or a missing token while the run is
    /// leased) with [`StoreError::LeaseLost`], and releases the lease on
    /// success.
    fn commit(&self, id: &RunId, commit: Commit) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Appends one journal entry while fencing on the advance lease.
    ///
    /// The append is rejected with [`StoreError::LeaseLost`] unless
    /// `lease_token` still owns the run, the lease has not expired by the
    /// backend's clock, and the run is non-terminal. `tenant` scopes the run
    /// exactly like the other `*_scoped` operations.
    fn append_entry_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        lease_token: &str,
        entry: Entry,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Releases the advance lease held by `token`, leaving the run unchanged.
    ///
    /// Used when an advance aborts before committing (panic, decode or replay
    /// failure) so the run is reclaimable immediately instead of after the
    /// lease expires. Releasing a stale token is a no-op.
    fn release_lease(&self, id: &RunId, token: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Releases `tenant`'s advance lease held by `token`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn release_lease_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        token: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let _ = (id, tenant, token);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Lists runs matching `filter`, newest first.
    fn list(&self, filter: RunFilter) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>>;

    /// Cancels a non-terminal run.
    ///
    /// `reason`, when present, is kept in the run's error column so `show` can
    /// display it. Returns `false` when the run does not exist or is already
    /// terminal.
    fn cancel(&self, id: &RunId, reason: Option<String>)
    -> BoxFuture<'_, Result<bool, StoreError>>;

    /// Moves a failed run back to `Pending`, clearing its error and wake time.
    ///
    /// The journal is kept, so replay still returns every recorded step result
    /// (including recorded failures) and completed steps are never re-executed.
    /// A run that failed inside a recorded step will replay that same failure
    /// unless the workflow code no longer reaches the failed entry; retry is
    /// intended for runs that failed outside a step (for example after a crash)
    /// or after the workflow was fixed.
    fn retry(&self, id: &RunId) -> BoxFuture<'_, Result<bool, StoreError>>;

    /// Deletes terminal runs last updated before `before`, returning the count.
    fn prune(&self, before: DateTime<Utc>) -> BoxFuture<'_, Result<u64, StoreError>>;

    /// Returns sleeping runs whose wake time is at or before `now`, earliest first.
    fn overdue(&self, now: DateTime<Utc>) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>>;

    /// Claims up to `limit` non-terminal runs whose wake time is due at `now`.
    ///
    /// This is the system-wide recovery path: unlike the other unscoped
    /// methods it sees runs of every tenant, and each returned record carries
    /// its [`tenant_id`](RunRecord::tenant_id) so the recovery worker can
    /// advance it under the right tenant scope.
    ///
    /// Each claimed run's wake time is atomically pushed forward by `lease`, so
    /// concurrent recovery workers never claim the same run twice. Runs waiting
    /// for an external resume (no wake time) are never claimed. Claimed runs are
    /// returned earliest wake time first.
    fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>>;

    /// Creates a run owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn create_for_tenant(
        &self,
        run: NewRun,
        tenant: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let _ = (run, tenant);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Loads a run owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn load_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let _ = (id, tenant);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Claims a run owned by `tenant` for one advance.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn claim_run_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let _ = (id, tenant, lease, now);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Extends the lease of a run owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn renew_lease_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        token: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let _ = (id, tenant, token, lease, now);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Commits an advance for a run owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn commit_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        commit: Commit,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let _ = (id, tenant, commit);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Lists runs owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn list_for_tenant(
        &self,
        filter: RunFilter,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        let _ = (filter, tenant);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Cancels a non-terminal run owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn cancel_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let _ = (id, tenant, reason);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Retries a failed run owned by `tenant`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn retry_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let _ = (id, tenant);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Deletes terminal runs owned by `tenant` last updated before `before`.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn prune_for_tenant(
        &self,
        before: DateTime<Utc>,
        tenant: &str,
    ) -> BoxFuture<'_, Result<u64, StoreError>> {
        let _ = (before, tenant);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }

    /// Returns sleeping runs owned by `tenant` whose wake time is at or before
    /// `now`, earliest first.
    ///
    /// Default: fail closed with [`StoreError::TenantRequired`].
    fn overdue_for_tenant(
        &self,
        now: DateTime<Utc>,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        let _ = (now, tenant);
        Box::pin(async { Err(StoreError::TenantRequired) })
    }
}

/// Lease deadline: `now` pushed forward by `lease`.
/// Drops the trailing failed step entries so a retry re-executes them.
///
/// A failed step is the terminal journal entry of a failed run; replaying it
/// would deterministically return the recorded failure without running the
/// step again. Entries before the failed tail stay untouched so completed work
/// is still replayed.
pub(crate) fn strip_failed_tail(entries: &mut Vec<Entry>) {
    while matches!(
        entries.last(),
        Some(Entry::Step {
            status: StepStatus::Failed,
            ..
        })
    ) {
        entries.pop();
    }
}

pub(crate) fn lease_deadline(now: DateTime<Utc>, lease: Duration) -> DateTime<Utc> {
    let millis = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
    now.checked_add_signed(chrono::Duration::milliseconds(millis))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// A stored run with its tenant owner (`None` = single-tenant/legacy rows).
#[derive(Debug, Clone)]
struct StoredRun {
    tenant: Option<String>,
    record: RunRecord,
}

impl StoredRun {
    fn visible_to(&self, tenant: Option<&str>) -> bool {
        self.tenant.as_deref() == tenant
    }
}

/// Pending runs younger than this are not recovered: a worker may have
/// created the run and not yet enqueued its advance job.
pub(crate) const CLAIM_PENDING_GRACE_MS: i64 = 5_000;

/// In-memory store for tests and local tooling.
///
/// It is process-local and loses state on restart; it is never the production
/// default.
#[derive(Debug, Clone)]
pub struct InMemoryStore {
    runs: Arc<RwLock<BTreeMap<RunId, StoredRun>>>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Default for InMemoryStore {
    fn default() -> Self {
        Self {
            runs: Arc::default(),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }
}

impl InMemoryStore {
    /// Creates an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses `clock` for run timestamps and lease checks.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns a snapshot of an unscoped run.
    pub fn record(&self, id: &RunId) -> Option<RunRecord> {
        self.record_for_tenant(id, None)
    }

    /// Returns a snapshot of a run owned by `tenant`.
    pub fn record_for_tenant(&self, id: &RunId, tenant: Option<&str>) -> Option<RunRecord> {
        self.runs
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .filter(|stored| stored.visible_to(tenant))
            .map(|stored| stored.record.clone())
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

    fn insert(&self, run: NewRun, tenant: Option<String>) -> Result<(), StoreError> {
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
            StoredRun {
                tenant: tenant.clone(),
                record: RunRecord {
                    id: run.id,
                    tenant_id: tenant,
                    name: run.name,
                    input: run.input,
                    status: RunStatus::Pending,
                    entries: Vec::new(),
                    output: None,
                    error: None,
                    wake_at: None,
                    lease_token: None,
                    leased_until: None,
                    created_at: run.created_at,
                    updated_at: run.created_at,
                },
            },
        );
        Ok(())
    }

    fn load_scoped(&self, id: &RunId, tenant: Option<&str>) -> Option<RunRecord> {
        self.runs
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(id)
            .filter(|stored| stored.visible_to(tenant))
            .map(|stored| stored.record.clone())
    }

    fn claim_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> Option<RunRecord> {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let stored = runs.get_mut(id)?;
        if !stored.visible_to(tenant) {
            return None;
        }
        let run = &mut stored.record;
        if run.status.is_terminal() || run.leased_until.is_some_and(|until| until > now) {
            return None;
        }
        run.lease_token = Some(rume_foundation::id::uuid_v4().to_string());
        run.leased_until = Some(lease_deadline(now, lease));
        Some(run.clone())
    }

    fn renew_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        token: &str,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> bool {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(stored) = runs.get_mut(id) else {
            return false;
        };
        if !stored.visible_to(tenant) {
            return false;
        }
        let run = &mut stored.record;
        if run.lease_token.as_deref() != Some(token)
            || run.leased_until.is_none_or(|until| until <= now)
        {
            return false;
        }
        run.leased_until = Some(lease_deadline(now, lease));
        true
    }

    fn commit_scoped(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        commit: Commit,
    ) -> Result<(), StoreError> {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let stored = runs
            .get_mut(id)
            .filter(|stored| stored.visible_to(tenant))
            .ok_or_else(|| StoreError::NotFound(id.clone()))?;
        let run = &mut stored.record;
        if run.status.is_terminal() || run.lease_token != commit.lease_token {
            return Err(StoreError::LeaseLost(id.clone()));
        }
        run.entries.extend(commit.entries);
        run.status = commit.status;
        run.wake_at = commit.wake_at;
        run.output = commit.output;
        run.error = commit.error;
        run.lease_token = None;
        run.leased_until = None;
        run.updated_at = commit.updated_at;
        Ok(())
    }

    fn release_lease_scoped(&self, id: &RunId, tenant: Option<&str>, token: &str) -> bool {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(stored) = runs.get_mut(id) else {
            return false;
        };
        if !stored.visible_to(tenant) {
            return false;
        }
        let run = &mut stored.record;
        if run.lease_token.as_deref() != Some(token) {
            return false;
        }
        run.lease_token = None;
        run.leased_until = None;
        true
    }

    fn cancel_scoped(&self, id: &RunId, tenant: Option<&str>, reason: Option<String>) -> bool {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(stored) = runs.get_mut(id) else {
            return false;
        };
        if !stored.visible_to(tenant) {
            return false;
        }
        let run = &mut stored.record;
        if run.status.is_terminal() {
            return false;
        }
        run.status = RunStatus::Cancelled;
        run.wake_at = None;
        run.error = reason;
        run.lease_token = None;
        run.leased_until = None;
        run.updated_at = self.clock.now();
        true
    }

    fn list_scoped(&self, filter: &RunFilter, tenant: Option<&str>) -> Vec<RunRecord> {
        let runs = self
            .runs
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut records: Vec<RunRecord> = runs
            .values()
            .filter(|stored| stored.visible_to(tenant))
            .map(|stored| &stored.record)
            .filter(|run| filter.status.is_none_or(|status| run.status == status))
            .filter(|run| filter.name.as_deref().is_none_or(|name| run.name == name))
            .cloned()
            .collect();
        records.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        if let Some(limit) = filter.limit {
            records.truncate(limit);
        }
        records
    }

    fn retry_scoped(&self, id: &RunId, tenant: Option<&str>) -> bool {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(stored) = runs.get_mut(id) else {
            return false;
        };
        if !stored.visible_to(tenant) || stored.record.status != RunStatus::Failed {
            return false;
        }
        let run = &mut stored.record;
        run.status = RunStatus::Pending;
        run.wake_at = None;
        run.error = None;
        run.updated_at = self.clock.now();
        strip_failed_tail(&mut run.entries);
        true
    }

    fn prune_scoped(&self, before: DateTime<Utc>, tenant: Option<&str>) -> u64 {
        let mut runs = self
            .runs
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let previous = runs.len();
        runs.retain(|_, stored| {
            !(stored.visible_to(tenant)
                && stored.record.status.is_terminal()
                && stored.record.updated_at < before)
        });
        (previous - runs.len()) as u64
    }

    fn overdue_scoped(&self, now: DateTime<Utc>, tenant: Option<&str>) -> Vec<RunRecord> {
        let runs = self
            .runs
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut records: Vec<RunRecord> = runs
            .values()
            .filter(|stored| stored.visible_to(tenant))
            .map(|stored| &stored.record)
            .filter(|run| run.status == RunStatus::Sleeping)
            .filter(|run| run.wake_at.is_some_and(|wake_at| wake_at <= now))
            .cloned()
            .collect();
        records.sort_by(|a, b| a.wake_at.cmp(&b.wake_at).then_with(|| a.id.cmp(&b.id)));
        records
    }
}

impl Store for InMemoryStore {
    fn create(&self, run: NewRun) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move { self.insert(run, None) })
    }

    fn create_for_tenant(
        &self,
        run: NewRun,
        tenant: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { self.insert(run, Some(tenant)) })
    }

    fn load(&self, id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        Box::pin(async move { Ok(self.load_scoped(&id, None)) })
    }

    fn load_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { Ok(self.load_scoped(&id, Some(&tenant))) })
    }

    fn claim_run(
        &self,
        id: &RunId,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
        let id = id.clone();
        Box::pin(async move { Ok(self.claim_scoped(&id, None, lease, now)) })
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
        Box::pin(async move { Ok(self.claim_scoped(&id, Some(&tenant), lease, now)) })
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
        Box::pin(async move { Ok(self.renew_scoped(&id, None, &token, lease, now)) })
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
        Box::pin(async move { Ok(self.renew_scoped(&id, Some(&tenant), &token, lease, now)) })
    }

    fn commit(&self, id: &RunId, commit: Commit) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        Box::pin(async move { self.commit_scoped(&id, None, commit) })
    }

    fn commit_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        commit: Commit,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { self.commit_scoped(&id, Some(&tenant), commit) })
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
            let now = self.clock.now();
            let mut runs = self
                .runs
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            let stored = runs
                .get_mut(&id)
                .filter(|stored| stored.visible_to(tenant.as_deref()))
                .ok_or_else(|| StoreError::NotFound(id.clone()))?;
            let run = &mut stored.record;
            if run.status.is_terminal()
                || run.lease_token.as_deref() != Some(&lease_token)
                || run.leased_until.is_none_or(|until| until <= now)
            {
                return Err(StoreError::LeaseLost(id));
            }
            run.entries.push(entry);
            Ok(())
        })
    }

    fn release_lease(&self, id: &RunId, token: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let id = id.clone();
        let token = token.to_string();
        Box::pin(async move {
            self.release_lease_scoped(&id, None, &token);
            Ok(())
        })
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
        Box::pin(async move {
            self.release_lease_scoped(&id, Some(&tenant), &token);
            Ok(())
        })
    }

    fn list(&self, filter: RunFilter) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        Box::pin(async move { Ok(self.list_scoped(&filter, None)) })
    }

    fn list_for_tenant(
        &self,
        filter: RunFilter,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { Ok(self.list_scoped(&filter, Some(&tenant))) })
    }

    fn cancel(
        &self,
        id: &RunId,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        Box::pin(async move { Ok(self.cancel_scoped(&id, None, reason)) })
    }

    fn cancel_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
        reason: Option<String>,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { Ok(self.cancel_scoped(&id, Some(&tenant), reason)) })
    }

    fn retry(&self, id: &RunId) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        Box::pin(async move { Ok(self.retry_scoped(&id, None)) })
    }

    fn retry_for_tenant(
        &self,
        id: &RunId,
        tenant: &str,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        let id = id.clone();
        let tenant = tenant.to_string();
        Box::pin(async move { Ok(self.retry_scoped(&id, Some(&tenant))) })
    }

    fn prune(&self, before: DateTime<Utc>) -> BoxFuture<'_, Result<u64, StoreError>> {
        Box::pin(async move { Ok(self.prune_scoped(before, None)) })
    }

    fn prune_for_tenant(
        &self,
        before: DateTime<Utc>,
        tenant: &str,
    ) -> BoxFuture<'_, Result<u64, StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { Ok(self.prune_scoped(before, Some(&tenant))) })
    }

    fn overdue(&self, now: DateTime<Utc>) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        Box::pin(async move { Ok(self.overdue_scoped(now, None)) })
    }

    fn overdue_for_tenant(
        &self,
        now: DateTime<Utc>,
        tenant: &str,
    ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
        let tenant = tenant.to_string();
        Box::pin(async move { Ok(self.overdue_scoped(now, Some(&tenant))) })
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
            let claimed_wake = lease_deadline(now, lease);
            let mut runs = self
                .runs
                .write()
                .unwrap_or_else(|poison| poison.into_inner());

            // Why: recovery is system-wide, so it deliberately claims due runs
            // from every tenant instead of the unscoped NULL-tenant view.
            //
            // Mirrors the SQL predicate: a due wake time, an expired advance
            // lease when no wake time is set, or an old pending run that has no
            // wake time at all (crashed before enqueueing its advance job).
            let grace_cutoff = now - chrono::Duration::milliseconds(CLAIM_PENDING_GRACE_MS);
            let mut due: Vec<(DateTime<Utc>, RunId)> = runs
                .values()
                .filter(|stored| !stored.record.status.is_terminal())
                .filter_map(|stored| {
                    let record = &stored.record;
                    let lease_expired = record
                        .leased_until
                        .is_none_or(|leased_until| leased_until <= now);
                    let due_wake = record.wake_at.is_some_and(|wake_at| wake_at <= now);
                    let expired_lease = record.wake_at.is_none()
                        && record
                            .leased_until
                            .is_some_and(|leased_until| leased_until <= now);
                    let pending_grace = record.status == RunStatus::Pending
                        && record.wake_at.is_none()
                        && lease_expired
                        && record.updated_at <= grace_cutoff;
                    (due_wake || expired_lease || pending_grace).then(|| {
                        (
                            record.wake_at.unwrap_or(record.updated_at),
                            record.id.clone(),
                        )
                    })
                })
                .collect();
            due.sort();
            due.truncate(limit);

            let mut claimed = Vec::with_capacity(due.len());
            for (_, id) in due {
                // Why: `id` came from this same map while holding its write lock, so a
                // miss is not possible; skip defensively instead of panicking.
                let Some(stored) = runs.get_mut(&id) else {
                    continue;
                };
                stored.record.wake_at = Some(claimed_wake);
                claimed.push(stored.record.clone());
            }
            Ok(claimed)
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
                    lease_token: None,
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
                    lease_token: None,
                    updated_at: at(1),
                },
            )
            .await
            .expect_err("must fail");
        assert!(matches!(err, StoreError::NotFound(_)));
    }

    async fn seed(store: &InMemoryStore, id: &str, name: &str, created: i64) {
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

    async fn set_status(
        store: &InMemoryStore,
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
    async fn list_filters_by_status_and_name_and_returns_newest_first() {
        let store = InMemoryStore::new();
        seed(&store, "a", "alpha", 100).await;
        seed(&store, "b", "beta", 200).await;
        seed(&store, "c", "alpha", 300).await;
        seed(&store, "d", "alpha", 400).await;
        set_status(&store, "c", RunStatus::Failed, None, Some("boom"), 310).await;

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

        assert!(
            store
                .list(RunFilter::new().limit(0))
                .await
                .expect("list")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cancel_and_retry_only_transition_eligible_runs() {
        let store = InMemoryStore::new();
        seed(&store, "active", "wf", 100).await;
        seed(&store, "failed", "wf", 200).await;
        seed(&store, "done", "wf", 300).await;
        set_status(&store, "failed", RunStatus::Failed, None, Some("boom"), 210).await;
        set_status(&store, "done", RunStatus::Completed, None, None, 310).await;

        assert!(
            store
                .cancel(&RunId::from("active"), Some("tenant closed".into()))
                .await
                .expect("cancel")
        );
        let cancelled = store.record(&RunId::from("active")).expect("record");
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        assert_eq!(cancelled.error.as_deref(), Some("tenant closed"));
        assert!(
            !store
                .cancel(&RunId::from("active"), None)
                .await
                .expect("cancel")
        );
        assert!(
            !store
                .cancel(&RunId::from("done"), None)
                .await
                .expect("cancel")
        );
        assert!(
            !store
                .cancel(&RunId::from("missing"), None)
                .await
                .expect("cancel")
        );

        assert!(store.retry(&RunId::from("failed")).await.expect("retry"));
        let retried = store.record(&RunId::from("failed")).expect("record");
        assert_eq!(retried.status, RunStatus::Pending);
        assert!(retried.error.is_none());
        assert!(retried.wake_at.is_none());
        assert!(!store.retry(&RunId::from("failed")).await.expect("retry"));
        assert!(!store.retry(&RunId::from("done")).await.expect("retry"));
        assert!(!store.retry(&RunId::from("missing")).await.expect("retry"));
    }

    #[tokio::test]
    async fn cancel_and_retry_stamp_the_injected_clock() {
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(at(1_000)));
        let store = InMemoryStore::new().with_clock(clock.clone());
        seed(&store, "active", "wf", 100).await;
        seed(&store, "failed", "wf", 200).await;
        set_status(&store, "failed", RunStatus::Failed, None, Some("boom"), 210).await;

        assert!(
            store
                .cancel(&RunId::from("active"), None)
                .await
                .expect("cancel")
        );
        assert_eq!(
            store
                .record(&RunId::from("active"))
                .expect("record")
                .updated_at,
            at(1_000),
            "cancel must stamp the store clock"
        );

        clock.advance(Duration::from_secs(5));
        assert!(store.retry(&RunId::from("failed")).await.expect("retry"));
        assert_eq!(
            store
                .record(&RunId::from("failed"))
                .expect("record")
                .updated_at,
            at(1_005),
            "retry must stamp the store clock"
        );
    }

    #[tokio::test]
    async fn prune_removes_old_terminal_runs_and_overdue_returns_due_sleeps() {
        let store = InMemoryStore::new();
        seed(&store, "pending", "wf", 100).await;
        seed(&store, "sleeping", "wf", 200).await;
        seed(&store, "failed", "wf", 300).await;
        seed(&store, "completed", "wf", 400).await;
        set_status(
            &store,
            "sleeping",
            RunStatus::Sleeping,
            Some(500),
            None,
            210,
        )
        .await;
        set_status(&store, "failed", RunStatus::Failed, None, Some("boom"), 310).await;
        set_status(&store, "completed", RunStatus::Completed, None, None, 410).await;

        let overdue = store.overdue(at(499)).await.expect("overdue");
        assert!(overdue.is_empty());
        let overdue = store.overdue(at(500)).await.expect("overdue");
        assert_eq!(
            overdue.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["sleeping"]
        );

        assert_eq!(store.prune(at(350)).await.expect("prune"), 1);
        assert_eq!(store.len(), 3);
        assert!(store.record(&RunId::from("failed")).is_none());
        assert!(store.record(&RunId::from("completed")).is_some());

        assert_eq!(store.prune(at(1_000)).await.expect("prune"), 1);
        assert_eq!(store.len(), 2);
        assert!(store.record(&RunId::from("pending")).is_some());
    }

    #[tokio::test]
    async fn claim_due_leases_due_runs_and_ignores_ineligible_ones() {
        let store = InMemoryStore::new();
        seed(&store, "sleeping", "wf", 100).await;
        seed(&store, "pending-wake", "wf", 110).await;
        seed(&store, "waiting", "wf", 120).await;
        seed(&store, "completed", "wf", 130).await;
        seed(&store, "future", "wf", 140).await;

        set_status(
            &store,
            "sleeping",
            RunStatus::Sleeping,
            Some(200),
            None,
            150,
        )
        .await;
        set_status(
            &store,
            "pending-wake",
            RunStatus::Pending,
            Some(210),
            None,
            160,
        )
        .await;
        set_status(&store, "waiting", RunStatus::Waiting, None, None, 170).await;
        set_status(
            &store,
            "completed",
            RunStatus::Completed,
            Some(100),
            None,
            180,
        )
        .await;
        set_status(&store, "future", RunStatus::Sleeping, Some(500), None, 190).await;

        let lease = Duration::from_secs(60);
        let claimed = store.claim_due(at(300), lease, 10).await.expect("claim");
        assert_eq!(
            claimed
                .iter()
                .map(|run| run.id.as_str())
                .collect::<Vec<_>>(),
            ["sleeping", "pending-wake"]
        );
        assert!(claimed.iter().all(|run| run.wake_at == Some(at(360))));
        assert_eq!(
            store
                .record(&RunId::from("sleeping"))
                .expect("record")
                .wake_at,
            Some(at(360))
        );

        assert!(
            store
                .claim_due(at(300), lease, 10)
                .await
                .expect("claim")
                .is_empty()
        );

        let after_lease = store.claim_due(at(360), lease, 10).await.expect("claim");
        assert_eq!(
            after_lease
                .iter()
                .map(|run| run.id.as_str())
                .collect::<Vec<_>>(),
            ["pending-wake", "sleeping"]
        );

        let limited = store.claim_due(at(420), lease, 1).await.expect("claim");
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id.as_str(), "pending-wake");

        assert!(
            store
                .claim_due(at(420), lease, 0)
                .await
                .expect("claim")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn claim_due_recovers_null_wakes_and_expired_leases_but_not_active_ones() {
        fn set_lease(store: &InMemoryStore, id: &str, leased_until: i64) {
            let mut runs = store.runs.write().unwrap();
            runs.get_mut(&RunId::from(id))
                .expect("seeded run")
                .record
                .leased_until = Some(at(leased_until));
        }

        let store = InMemoryStore::new();
        for id in [
            "sleeping",
            "pending-old",
            "pending-new",
            "lease-expired",
            "lease-active",
        ] {
            seed(&store, id, "wf", 100).await;
        }

        set_status(
            &store,
            "sleeping",
            RunStatus::Sleeping,
            Some(100),
            None,
            100,
        )
        .await;
        set_status(&store, "pending-old", RunStatus::Pending, None, None, 100).await;
        set_status(&store, "pending-new", RunStatus::Pending, None, None, 199).await;
        set_status(
            &store,
            "lease-expired",
            RunStatus::Sleeping,
            None,
            None,
            100,
        )
        .await;
        set_lease(&store, "lease-expired", 150);
        set_status(&store, "lease-active", RunStatus::Pending, None, None, 100).await;
        set_lease(&store, "lease-active", 250);

        let claimed = store
            .claim_due(at(200), Duration::from_secs(60), 10)
            .await
            .expect("claim");
        let ids: Vec<&str> = claimed.iter().map(|run| run.id.as_str()).collect();
        assert!(ids.contains(&"sleeping"), "{ids:?}");
        assert!(ids.contains(&"pending-old"), "{ids:?}");
        assert!(ids.contains(&"lease-expired"), "{ids:?}");
        assert!(!ids.contains(&"pending-new"), "inside grace: {ids:?}");
        assert!(!ids.contains(&"lease-active"), "active lease: {ids:?}");
    }

    #[tokio::test]
    async fn claim_run_fences_commits_and_reclaims_expired_leases() {
        let store = InMemoryStore::new();
        seed(&store, "run-1", "wf", 100).await;
        let id = RunId::from("run-1");
        let lease = Duration::from_secs(30);

        let first = store
            .claim_run(&id, lease, at(200))
            .await
            .expect("claim")
            .expect("first claim");
        assert_eq!(first.leased_until, Some(at(230)));
        let first_token = first.lease_token.clone().expect("token");
        assert!(
            store
                .claim_run(&id, lease, at(200))
                .await
                .expect("claim")
                .is_none(),
            "a held lease cannot be claimed twice"
        );
        assert!(
            store
                .claim_run(&id, lease, at(229))
                .await
                .expect("claim")
                .is_none(),
            "a lease is held until it expires"
        );

        let reclaimed = store
            .claim_run(&id, lease, at(230))
            .await
            .expect("claim")
            .expect("an expired lease is reclaimable");
        let reclaimed_token = reclaimed.lease_token.expect("token");
        assert_ne!(first_token, reclaimed_token);

        let stale = store
            .commit(
                &id,
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: Some(first_token),
                    updated_at: at(231),
                },
            )
            .await
            .expect_err("a stale token must not commit");
        assert_eq!(stale, StoreError::LeaseLost(id.clone()));

        let missing = store
            .commit(
                &id,
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: None,
                    updated_at: at(231),
                },
            )
            .await
            .expect_err("a leased run needs its token");
        assert_eq!(missing, StoreError::LeaseLost(id.clone()));

        store
            .commit(
                &id,
                Commit {
                    entries: Vec::new(),
                    status: RunStatus::Completed,
                    wake_at: None,
                    output: None,
                    error: None,
                    lease_token: Some(reclaimed_token),
                    updated_at: at(232),
                },
            )
            .await
            .expect("the lease holder commits");
        let record = store.record(&id).expect("record");
        assert_eq!(record.status, RunStatus::Completed);
        assert!(record.lease_token.is_none());
        assert!(record.leased_until.is_none());
        assert!(
            store
                .claim_run(&id, lease, at(300))
                .await
                .expect("claim")
                .is_none(),
            "terminal runs cannot be claimed"
        );
    }

    #[tokio::test]
    async fn cancel_revokes_the_advance_lease() {
        let store = InMemoryStore::new();
        seed(&store, "run-1", "wf", 100).await;
        let id = RunId::from("run-1");

        let claimed = store
            .claim_run(&id, Duration::from_secs(30), at(200))
            .await
            .expect("claim")
            .expect("claimed");
        let token = claimed.lease_token.expect("token");

        assert!(
            store
                .cancel(&id, Some("tenant closed".into()))
                .await
                .expect("cancel")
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
                    updated_at: at(201),
                },
            )
            .await
            .expect_err("cancellation revokes the lease");
        assert_eq!(err, StoreError::LeaseLost(id.clone()));

        let record = store.record(&id).expect("record");
        assert_eq!(record.status, RunStatus::Cancelled);
        assert!(record.lease_token.is_none());
        assert!(record.leased_until.is_none());
    }
    #[tokio::test]
    async fn tenant_scoped_runs_are_isolated_in_memory() {
        let store = InMemoryStore::new();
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
        assert!(store.load(&id).await.expect("load").is_none());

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

        assert!(
            !store
                .cancel_for_tenant(&id, "tenant-b", None)
                .await
                .expect("cancel b")
        );
        assert!(
            store
                .cancel_for_tenant(&id, "tenant-a", Some("done".into()))
                .await
                .expect("cancel a")
        );
    }

    #[tokio::test]
    async fn tenant_maintenance_helpers_are_isolated_in_memory() {
        let store = InMemoryStore::new();
        let failed = RunId::from("failed-a");
        let due = RunId::from("due-a");
        let other = RunId::from("failed-b");
        for (id, tenant) in [
            (&failed, "tenant-a"),
            (&due, "tenant-a"),
            (&other, "tenant-b"),
        ] {
            store
                .create_for_tenant(
                    NewRun {
                        id: id.clone(),
                        name: "wf".to_string(),
                        input: b"{}".to_vec(),
                        created_at: at(10),
                    },
                    tenant,
                )
                .await
                .expect("create");
        }

        let commit = |status, wake_at, updated_at| Commit {
            entries: Vec::new(),
            status,
            wake_at,
            output: None,
            error: None,
            lease_token: None,
            updated_at,
        };
        store
            .commit_for_tenant(&failed, "tenant-a", commit(RunStatus::Failed, None, at(20)))
            .await
            .expect("commit failed");
        store
            .commit_for_tenant(
                &due,
                "tenant-a",
                commit(RunStatus::Sleeping, Some(at(30)), at(20)),
            )
            .await
            .expect("commit due");
        store
            .commit_for_tenant(&other, "tenant-b", commit(RunStatus::Failed, None, at(20)))
            .await
            .expect("commit other");

        assert!(
            !store
                .retry_for_tenant(&other, "tenant-a")
                .await
                .expect("cross-tenant retry")
        );
        assert!(
            store
                .retry_for_tenant(&failed, "tenant-a")
                .await
                .expect("retry")
        );
        assert_eq!(
            store
                .record_for_tenant(&other, Some("tenant-b"))
                .expect("other")
                .status,
            RunStatus::Failed,
            "retry must not touch another tenant's run"
        );

        let overdue = store
            .overdue_for_tenant(at(100), "tenant-a")
            .await
            .expect("overdue");
        assert_eq!(
            overdue.iter().map(|run| run.id.clone()).collect::<Vec<_>>(),
            vec![due]
        );
        assert!(
            store
                .overdue_for_tenant(at(100), "tenant-b")
                .await
                .expect("overdue b")
                .is_empty()
        );
        assert!(
            store
                .overdue(at(100))
                .await
                .expect("unscoped overdue")
                .is_empty()
        );

        assert_eq!(
            store
                .prune_for_tenant(at(100), "tenant-b")
                .await
                .expect("prune b"),
            1
        );
        assert!(store.record_for_tenant(&other, Some("tenant-b")).is_none());
        assert!(
            store.record_for_tenant(&failed, Some("tenant-a")).is_some(),
            "prune must not touch another tenant's run"
        );
    }
    /// Store that keeps the default tenant-aware methods.
    struct DefaultTenantStore;

    impl Store for DefaultTenantStore {
        fn create(&self, _run: NewRun) -> BoxFuture<'_, Result<(), StoreError>> {
            Box::pin(async { Ok(()) })
        }

        fn load(&self, _id: &RunId) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
            Box::pin(async { Ok(None) })
        }

        fn claim_run(
            &self,
            _id: &RunId,
            _lease: Duration,
            _now: DateTime<Utc>,
        ) -> BoxFuture<'_, Result<Option<RunRecord>, StoreError>> {
            Box::pin(async { Ok(None) })
        }

        fn renew_lease(
            &self,
            _id: &RunId,
            _token: &str,
            _lease: Duration,
            _now: DateTime<Utc>,
        ) -> BoxFuture<'_, Result<bool, StoreError>> {
            Box::pin(async { Ok(false) })
        }

        fn commit(&self, _id: &RunId, _commit: Commit) -> BoxFuture<'_, Result<(), StoreError>> {
            Box::pin(async { Ok(()) })
        }

        fn append_entry_scoped(
            &self,
            _id: &RunId,
            _tenant: Option<&str>,
            _lease_token: &str,
            _entry: Entry,
        ) -> BoxFuture<'_, Result<(), StoreError>> {
            Box::pin(async { Ok(()) })
        }

        fn release_lease(
            &self,
            _id: &RunId,
            _token: &str,
        ) -> BoxFuture<'_, Result<(), StoreError>> {
            Box::pin(async { Ok(()) })
        }

        fn list(&self, _filter: RunFilter) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn cancel(
            &self,
            _id: &RunId,
            _reason: Option<String>,
        ) -> BoxFuture<'_, Result<bool, StoreError>> {
            Box::pin(async { Ok(false) })
        }

        fn retry(&self, _id: &RunId) -> BoxFuture<'_, Result<bool, StoreError>> {
            Box::pin(async { Ok(false) })
        }

        fn prune(&self, _before: DateTime<Utc>) -> BoxFuture<'_, Result<u64, StoreError>> {
            Box::pin(async { Ok(0) })
        }

        fn overdue(
            &self,
            _now: DateTime<Utc>,
        ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn claim_due(
            &self,
            _now: DateTime<Utc>,
            _lease: Duration,
            _limit: usize,
        ) -> BoxFuture<'_, Result<Vec<RunRecord>, StoreError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[tokio::test]
    async fn tenant_scoped_methods_fail_closed_by_default() {
        let store = DefaultTenantStore;
        let id = RunId::from("run");
        assert!(matches!(
            store.load_for_tenant(&id, "tenant").await,
            Err(StoreError::TenantRequired)
        ));
        assert!(matches!(
            store.cancel_for_tenant(&id, "tenant", None).await,
            Err(StoreError::TenantRequired)
        ));
        assert!(matches!(
            store
                .commit_for_tenant(
                    &id,
                    "tenant",
                    Commit {
                        entries: Vec::new(),
                        status: RunStatus::Completed,
                        wake_at: None,
                        output: None,
                        error: None,
                        lease_token: None,
                        updated_at: at(1),
                    },
                )
                .await,
            Err(StoreError::TenantRequired)
        ));
        assert!(matches!(
            store.list_for_tenant(RunFilter::new(), "tenant").await,
            Err(StoreError::TenantRequired)
        ));
        assert!(matches!(
            store.retry_for_tenant(&id, "tenant").await,
            Err(StoreError::TenantRequired)
        ));
        assert!(matches!(
            store.prune_for_tenant(at(1), "tenant").await,
            Err(StoreError::TenantRequired)
        ));
        assert!(matches!(
            store.overdue_for_tenant(at(1), "tenant").await,
            Err(StoreError::TenantRequired)
        ));
    }
}
