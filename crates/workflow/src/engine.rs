//! The replay engine.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::entry::Entry;
use crate::error::Error;
use crate::lease::{LeaseHeartbeatGuard, LeaseRenewer, run_cancellable};
use crate::run::{Run, RunJournal};
use crate::store::{BoxFuture, Commit, NewRun, RunId, RunStatus, Store, StoreError};
use crate::workflow::Workflow;

/// Default lease held by one advance before another worker may reclaim it.
///
/// The lease is renewed by [`Engine::advance`] at one third of this duration,
/// and the in-flight step is cancelled if renewal reports the lease lost. Steps
/// are still at-least-once (a crashed worker's step can run again), so make
/// them idempotent.
pub const DEFAULT_ADVANCE_LEASE: Duration = Duration::from_secs(300);

/// Renews an advance's lease through its [`Store`].
struct StoreLeaseRenewer<S> {
    store: S,
    id: RunId,
    tenant: Option<String>,
    token: String,
    lease: Duration,
}

impl<S: Store + Clone> LeaseRenewer for StoreLeaseRenewer<S> {
    type Error = StoreError;

    fn lease_ttl(&self) -> Duration {
        self.lease
    }

    fn renew(&self) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        let store = self.store.clone();
        let id = self.id.clone();
        let tenant = self.tenant.clone();
        let token = self.token.clone();
        let lease = self.lease;
        async move {
            let now = rume_foundation::time::now();
            match tenant {
                Some(tenant) => {
                    store
                        .renew_lease_for_tenant(&id, &tenant, &token, lease, now)
                        .await
                }
                None => store.renew_lease(&id, &token, lease, now).await,
            }
        }
    }
}

/// Result of one advance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Advance<O> {
    /// The workflow finished with this output.
    Completed(O),
    /// The run is sleeping until a wake time.
    Suspended {
        /// Next wake time, if known.
        wake_at: Option<DateTime<Utc>>,
    },
    /// Another advance holds the run lease; no work was done.
    ///
    /// `leased_until` is best effort: it is read after the claim fails, so it
    /// is `None` when the lease expired (or the run changed) in between. A
    /// busy advance is not an error; the lease holder owns the continuation.
    Busy {
        /// Expiry of the lease held by the other advance, when known.
        leased_until: Option<DateTime<Utc>>,
    },
    /// The run had already finished; no work was done.
    AlreadyFinished(RunStatus),
}

/// Drives workflows against a [`Store`].
pub struct Engine<S> {
    store: S,
}

impl<S: Store> Engine<S> {
    /// Creates an engine over `store`.
    pub fn new(store: S) -> Self {
        Self { store }
    }

    /// Returns the backing store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Persists a new run for `workflow` and returns its ID.
    pub async fn start<W: Workflow>(&self, workflow: &W) -> Result<RunId, Error> {
        self.start_inner(workflow, None).await
    }

    /// Persists a new run owned by `tenant` and returns its ID.
    pub async fn start_for_tenant<W: Workflow>(
        &self,
        tenant: &str,
        workflow: &W,
    ) -> Result<RunId, Error> {
        self.start_inner(workflow, Some(tenant)).await
    }

    async fn start_inner<W: Workflow>(
        &self,
        workflow: &W,
        tenant: Option<&str>,
    ) -> Result<RunId, Error> {
        let id = RunId::generate();
        let input = serde_json::to_vec(workflow)?;
        let now = rume_foundation::time::now();

        let run = NewRun {
            id: id.clone(),
            name: W::NAME.to_string(),
            input,
            created_at: now,
        };
        match tenant {
            Some(tenant) => self.store.create_for_tenant(run, tenant).await,
            None => self.store.create(run).await,
        }
        .map_err(store_error)?;

        Ok(id)
    }

    /// Executes one advance of run `id` as workflow type `W`.
    ///
    /// Replays the workflow from the top, returns recorded step results, runs
    /// new steps, and commits new journal entries with the resulting status in
    /// one store operation.
    ///
    /// The advance claims the run lease first. If another advance already holds
    /// it, [`Advance::Busy`] is returned and no workflow code runs. While the
    /// workflow executes, the lease is renewed at one third of
    /// [`DEFAULT_ADVANCE_LEASE`]; if renewal reports the lease lost, the
    /// in-flight step is dropped and an [`Error::Store`] lease-lost error is
    /// returned without committing. A panic or a failed commit leaves the lease
    /// in place until it expires, so recovery can reclaim the run.
    pub async fn advance<W: Workflow>(&self, id: &RunId) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        self.advance_inner::<W>(id, None).await
    }

    /// Executes one advance of `id` as tenant `tenant`.
    ///
    /// Shares the replay/lease logic with [`Self::advance`], but every store
    /// operation is scoped to the tenant so another tenant's run can never be
    /// claimed or committed.
    pub async fn advance_for_tenant<W: Workflow>(
        &self,
        tenant: &str,
        id: &RunId,
    ) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        self.advance_inner::<W>(id, Some(tenant)).await
    }

    async fn advance_inner<W: Workflow>(
        &self,
        id: &RunId,
        tenant: Option<&str>,
    ) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        let now = rume_foundation::time::now();
        let claimed = match tenant {
            Some(tenant) => {
                self.store
                    .claim_run_for_tenant(id, tenant, DEFAULT_ADVANCE_LEASE, now)
                    .await
            }
            None => self.store.claim_run(id, DEFAULT_ADVANCE_LEASE, now).await,
        }
        .map_err(store_error)?;
        let Some(record) = claimed else {
            let record = match tenant {
                Some(tenant) => self.store.load_for_tenant(id, tenant).await,
                None => self.store.load(id).await,
            }
            .map_err(store_error)?;
            return match record {
                None => Err(Error::Store(format!("workflow run '{id}' not found"))),
                Some(record) if record.status.is_terminal() => {
                    Ok(Advance::AlreadyFinished(record.status))
                }
                Some(record) => Ok(Advance::Busy {
                    leased_until: record.leased_until,
                }),
            };
        };
        let lease_token = record
            .lease_token
            .clone()
            .ok_or_else(|| Error::Store(format!("claimed run '{id}' has no lease token")))?;

        let workflow: W = serde_json::from_slice(&record.input).map_err(Error::from)?;
        let recorded = record.entries.clone();
        let journal = Arc::new(StoreJournal {
            store: self.store.clone(),
            id: id.clone(),
            tenant: tenant.map(str::to_string),
            lease_token: lease_token.clone(),
        });
        let run = Run::new(id.clone(), now, recorded).with_journal(journal);

        // Why: hold the advance lease with a heartbeat while the workflow runs;
        // a long step must not be reclaimed by recovery mid-flight. The guard
        // aborts its renewal task when dropped.
        let lease_guard = LeaseHeartbeatGuard::spawn(StoreLeaseRenewer {
            store: self.store.clone(),
            id: id.clone(),
            tenant: tenant.map(|tenant| tenant.to_string()),
            token: lease_token.clone(),
            lease: DEFAULT_ADVANCE_LEASE,
        });
        let lost = lease_guard.lost();

        let outcome = run_cancellable(workflow.run(&run), Some(&lost)).await;
        let flush = run.flush_pending().await;
        let replay_check = run.finish_replay();
        let entries = run.take_new_entries();
        let Some(outcome) = outcome else {
            drop(lease_guard);
            return Err(Error::Store(format!(
                "workflow run '{id}' lease lost during advance; in-flight step cancelled"
            )));
        };
        drop(lease_guard);
        flush?;
        replay_check?;

        match outcome {
            Ok(output) => {
                let bytes = serde_json::to_vec(&output)?;
                self.commit_run(
                    id,
                    tenant,
                    Commit {
                        entries,
                        status: RunStatus::Completed,
                        wake_at: None,
                        output: Some(bytes),
                        error: None,
                        lease_token: Some(lease_token),
                        updated_at: now,
                    },
                )
                .await?;
                Ok(Advance::Completed(output))
            }
            Err(Error::Suspended { wake_at }) => {
                self.commit_run(
                    id,
                    tenant,
                    Commit {
                        entries,
                        status: RunStatus::Sleeping,
                        wake_at,
                        output: None,
                        error: None,
                        lease_token: Some(lease_token),
                        updated_at: now,
                    },
                )
                .await?;
                Ok(Advance::Suspended { wake_at })
            }
            Err(err) => {
                self.commit_run(
                    id,
                    tenant,
                    Commit {
                        entries,
                        status: RunStatus::Failed,
                        wake_at: None,
                        output: None,
                        error: Some(err.to_string()),
                        lease_token: Some(lease_token),
                        updated_at: now,
                    },
                )
                .await?;
                Err(err)
            }
        }
    }

    async fn commit_run(
        &self,
        id: &RunId,
        tenant: Option<&str>,
        commit: Commit,
    ) -> Result<(), Error> {
        let result = match tenant {
            Some(tenant) => self.store.commit_for_tenant(id, tenant, commit).await,
            None => self.store.commit(id, commit).await,
        };
        result.map_err(store_error)
    }

    /// Cancels a non-terminal run.
    pub async fn cancel(&self, id: &RunId, reason: Option<String>) -> Result<bool, Error> {
        self.store.cancel(id, reason).await.map_err(store_error)
    }

    /// Cancels a non-terminal run owned by `tenant`.
    pub async fn cancel_for_tenant(
        &self,
        tenant: &str,
        id: &RunId,
        reason: Option<String>,
    ) -> Result<bool, Error> {
        self.store
            .cancel_for_tenant(id, tenant, reason)
            .await
            .map_err(store_error)
    }

    /// Starts `workflow` and advances it once.
    pub async fn start_and_advance<W: Workflow>(
        &self,
        workflow: W,
    ) -> Result<Advance<W::Output>, Error>
    where
        S: Clone,
    {
        let id = self.start(&workflow).await?;
        self.advance::<W>(&id).await
    }
}

/// Commits journal entries through the run's advance lease.
struct StoreJournal<S: Store> {
    store: S,
    id: RunId,
    tenant: Option<String>,
    lease_token: String,
}

impl<S: Store> RunJournal for StoreJournal<S> {
    fn append<'a>(&'a self, entry: Entry) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            self.store
                .append_entry_scoped(&self.id, self.tenant.as_deref(), &self.lease_token, entry)
                .await
                .map_err(store_error)
        })
    }
}

fn store_error(err: StoreError) -> Error {
    Error::Store(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::Run;
    use crate::store::InMemoryStore;
    use crate::workflow::Workflow;

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct Counter;

    impl Workflow for Counter {
        const NAME: &'static str = "counter";
        type Output = u8;

        async fn run(self, _run: &Run) -> Result<u8, Error> {
            Ok(7)
        }
    }

    #[tokio::test]
    async fn tenant_advance_only_sees_its_own_run() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine
            .start_for_tenant("tenant-a", &Counter)
            .await
            .expect("start");

        let err = engine
            .advance_for_tenant::<Counter>("tenant-b", &id)
            .await
            .expect_err("cross-tenant advance must fail");
        assert!(err.to_string().contains("not found"), "{err}");

        let advance = engine
            .advance_for_tenant::<Counter>("tenant-a", &id)
            .await
            .expect("owner advance");
        assert_eq!(advance, Advance::Completed(7));

        let unscoped = engine
            .advance::<Counter>(&id)
            .await
            .expect_err("unscoped advance must not see tenant rows");
        assert!(unscoped.to_string().contains("not found"), "{unscoped}");
    }

    #[tokio::test]
    async fn tenant_cancel_only_cancels_own_run() {
        let engine = Engine::new(InMemoryStore::new());
        let id = engine
            .start_for_tenant("tenant-a", &Counter)
            .await
            .expect("start");
        assert!(
            !engine
                .cancel_for_tenant("tenant-b", &id, None)
                .await
                .expect("cancel b")
        );
        assert!(
            engine
                .cancel_for_tenant("tenant-a", &id, None)
                .await
                .expect("cancel a")
        );
    }
}
