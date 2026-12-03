//! The replay engine.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use crate::entry::Entry;
use crate::error::Error;
use crate::run::Run;
use crate::store::{Commit, NewRun, RunId, RunStatus, Store, StoreError};
use crate::workflow::Workflow;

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
    pub async fn advance<W: Workflow>(&self, id: &RunId) -> Result<Advance<W::Output>, Error> {
        let record = self
            .store
            .load(id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| Error::Store(format!("workflow run '{id}' not found")))?;

        if record.status.is_terminal() {
            return Ok(Advance::AlreadyFinished(record.status));
        }

        let now = rume_foundation::time::now();
        let workflow: W = serde_json::from_slice(&record.input).map_err(Error::from)?;
        let recorded = index_entries(&record.entries)?;
        let run = Run::new(id.clone(), now, recorded);

        let outcome = workflow.run(&run).await;
        let entries = run.take_new_entries();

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
    ) -> Result<Advance<W::Output>, Error> {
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
