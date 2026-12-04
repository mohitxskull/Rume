//! The replay engine.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::entry::Entry;
use crate::error::Error;
use crate::lease::{LeaseHeartbeatGuard, LeaseRenewer, run_cancellable};
use crate::run::Run;
use crate::store::{Commit, NewRun, RunId, RunStatus, Store, StoreError};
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
        let token = self.token.clone();
        let lease = self.lease;
        async move {
            store
                .renew_lease(&id, &token, lease, rume_foundation::time::now())
                .await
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
        let id = RunId::generate();
        let input = serde_json::to_vec(workflow)?;
        let now = rume_foundation::time::now();

        self.store
            .create(NewRun {
                id: id.clone(),
                name: W::NAME.to_string(),
                input,
                created_at: now,
            })
            .await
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
        let now = rume_foundation::time::now();
        let Some(record) = self
            .store
            .claim_run(id, DEFAULT_ADVANCE_LEASE, now)
            .await
            .map_err(store_error)?
        else {
            let record = self.store.load(id).await.map_err(store_error)?;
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
        let recorded = index_entries(&record.entries)?;
        let run = Run::new(id.clone(), now, recorded);

        // Why: hold the advance lease with a heartbeat while the workflow runs;
        // a long step must not be reclaimed by recovery mid-flight. The guard
        // aborts its renewal task when dropped.
        let lease_guard = LeaseHeartbeatGuard::spawn(StoreLeaseRenewer {
            store: self.store.clone(),
            id: id.clone(),
            token: lease_token.clone(),
            lease: DEFAULT_ADVANCE_LEASE,
        });
        let lost = lease_guard.lost();

        let outcome = run_cancellable(workflow.run(&run), Some(&lost)).await;
        let entries = run.take_new_entries();
        let Some(outcome) = outcome else {
            drop(lease_guard);
            return Err(Error::Store(format!(
                "workflow run '{id}' lease lost during advance; in-flight step cancelled"
            )));
        };
        drop(lease_guard);

        match outcome {
            Ok(output) => {
                let bytes = serde_json::to_vec(&output)?;
                self.store
                    .commit(
                        id,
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
                    .await
                    .map_err(store_error)?;
                Ok(Advance::Completed(output))
            }
            Err(Error::Suspended { wake_at }) => {
                self.store
                    .commit(
                        id,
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
                    .await
                    .map_err(store_error)?;
                Ok(Advance::Suspended { wake_at })
            }
            Err(err) => {
                self.store
                    .commit(
                        id,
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
                    .await
                    .map_err(store_error)?;
                Err(err)
            }
        }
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

fn index_entries(entries: &[Entry]) -> Result<BTreeMap<String, Entry>, Error> {
    let mut map = BTreeMap::new();
    for entry in entries {
        let key = entry.key();
        if map.insert(key.clone(), entry.clone()).is_some() {
            return Err(Error::NonDeterministic(format!(
                "duplicate recorded entry '{key}'"
            )));
        }
    }
    Ok(map)
}

fn store_error(err: StoreError) -> Error {
    Error::Store(err.to_string())
}
