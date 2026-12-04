//! The `Run` handle passed to workflows, with recorded steps and sleeps.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, IntoFuture};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Serialize, de::DeserializeOwned};

use crate::entry::{Entry, StepStatus};
use crate::error::Error;
use crate::store::{BoxFuture, RunId};

struct DepthGuard<'a>(&'a AtomicUsize);

impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Execution context for one workflow advance.
///
/// `Run` exposes recorded steps, sleeps, and a fixed clock. It is borrowed by
/// the workflow's `run` method and is not `Clone`.
pub struct Run {
    id: RunId,
    now: DateTime<Utc>,
    recorded: BTreeMap<String, Entry>,
    seen_steps: Mutex<BTreeSet<String>>,
    new_entries: Mutex<Vec<Entry>>,
    step_depth: AtomicUsize,
    sleep_index: AtomicU32,
    suspended: AtomicBool,
    wake_at: Mutex<Option<DateTime<Utc>>>,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("id", &self.id)
            .field("now", &self.now)
            .field("recorded_entries", &self.recorded.len())
            .finish_non_exhaustive()
    }
}

impl Run {
    pub(crate) fn new(id: RunId, now: DateTime<Utc>, recorded: BTreeMap<String, Entry>) -> Self {
        let seen_steps = recorded
            .keys()
            .filter(|key| key.starts_with("step:"))
            .cloned()
            .collect();
        Self {
            id,
            now,
            recorded,
            seen_steps: Mutex::new(seen_steps),
            new_entries: Mutex::new(Vec::new()),
            step_depth: AtomicUsize::new(0),
            sleep_index: AtomicU32::new(0),
            suspended: AtomicBool::new(false),
            wake_at: Mutex::new(None),
        }
    }

    /// Run ID.
    pub fn id(&self) -> &RunId {
        &self.id
    }

    /// Fixed current time for this advance.
    ///
    /// Use this instead of `Utc::now()` so replay and tests are deterministic.
    pub fn now(&self) -> DateTime<Utc> {
        self.now
    }

    /// Executes `work` once and records its result under `name`.
    ///
    /// On replay, the recorded result is returned without polling `work`.
    /// Pass a lazy future (an `async` block or `async fn` call), never an
    /// already-spawned task.
    pub fn step<'w, T, F>(&'w self, name: impl Into<String>, work: F) -> StepBuilder<'w, T>
    where
        T: Serialize + DeserializeOwned + 'w,
        F: Future<Output = Result<T, Error>> + Send + 'w,
    {
        StepBuilder {
            future: Box::pin(self.execute_step(name.into(), work)),
        }
    }

    /// Suspends until `duration` has elapsed.
    pub async fn sleep(&self, duration: Duration) -> Result<(), Error> {
        let delta = chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::MAX);
        let wake_at = self
            .now
            .checked_add_signed(delta)
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        self.sleep_until(wake_at).await
    }

    /// Suspends until `wake_at`.
    pub async fn sleep_until(&self, wake_at: DateTime<Utc>) -> Result<(), Error> {
        if self.step_depth.load(Ordering::SeqCst) > 0 {
            return Err(Error::NonDeterministic("sleep inside a step".to_string()));
        }
        if let Some(err) = self.current_suspension() {
            return Err(err);
        }

        let index = self.sleep_index.fetch_add(1, Ordering::SeqCst) + 1;
        let key = format!("sleep:{index}");

        match self.recorded.get(&key) {
            Some(Entry::Sleep {
                wake_at: recorded, ..
            }) => {
                if self.now >= *recorded {
                    Ok(())
                } else {
                    Err(self.suspend(*recorded))
                }
            }
            Some(other) => Err(Error::NonDeterministic(format!(
                "recorded entry '{}' is not a sleep",
                other.key()
            ))),
            None => {
                self.push_entry(Entry::sleep(index, wake_at));
                Err(self.suspend(wake_at))
            }
        }
    }

    pub(crate) fn take_new_entries(&self) -> Vec<Entry> {
        let mut entries = self
            .new_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        std::mem::take(&mut *entries)
    }

    fn push_entry(&self, entry: Entry) {
        self.new_entries
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(entry);
    }

    fn current_suspension(&self) -> Option<Error> {
        if self.suspended.load(Ordering::SeqCst) {
            let wake_at = *self
                .wake_at
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            Some(Error::suspend(wake_at))
        } else {
            None
        }
    }

    fn suspend(&self, wake_at: DateTime<Utc>) -> Error {
        self.suspended.store(true, Ordering::SeqCst);
        *self
            .wake_at
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(wake_at);
        Error::suspend(Some(wake_at))
    }

    async fn execute_step<T, F>(&self, name: String, work: F) -> Result<T, Error>
    where
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T, Error>>,
    {
        if let Some(err) = self.current_suspension() {
            return Err(err);
        }

        let key = format!("step:{name}");
        if let Some(entry) = self.recorded.get(&key) {
            return replay_step(&name, entry);
        }

        {
            let mut seen = self
                .seen_steps
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !seen.insert(key) {
                return Err(Error::NonDeterministic(format!(
                    "duplicate step name '{name}'"
                )));
            }
        }

        if self.step_depth.load(Ordering::SeqCst) > 0 {
            return Err(Error::NonDeterministic(format!("nested step '{name}'")));
        }

        let result = {
            self.step_depth.fetch_add(1, Ordering::SeqCst);
            let _guard = DepthGuard(&self.step_depth);
            work.await
        };

        match &result {
            Ok(value) => {
                let output = serde_json::to_vec(value)?;
                self.push_entry(Entry::completed_step(name, output));
            }
            Err(err) if err.is_suspended() => return Err(err.clone()),
            Err(err) => self.push_entry(Entry::failed_step(name, err.to_string())),
        }

        result
    }
}

fn replay_step<T: DeserializeOwned>(name: &str, entry: &Entry) -> Result<T, Error> {
    match entry {
        Entry::Step {
            status: StepStatus::Completed,
            output: Some(output),
            ..
        } => serde_json::from_slice(output).map_err(Error::from),
        Entry::Step {
            status: StepStatus::Failed,
            error,
            ..
        } => Err(Error::Step {
            step: name.to_string(),
            message: error.clone().unwrap_or_else(|| "step failed".to_string()),
        }),
        Entry::Step { .. } => Err(Error::NonDeterministic(format!(
            "step '{name}' has an incomplete recorded entry"
        ))),
        other => Err(Error::NonDeterministic(format!(
            "recorded entry '{}' is not a step",
            other.key()
        ))),
    }
}

/// Awaitable step handle returned by [`Run::step`].
pub struct StepBuilder<'a, T> {
    future: BoxFuture<'a, Result<T, Error>>,
}

impl<'a, T> IntoFuture for StepBuilder<'a, T>
where
    T: 'a,
{
    type Output = Result<T, Error>;
    type IntoFuture = BoxFuture<'a, Result<T, Error>>;

    fn into_future(self) -> Self::IntoFuture {
        self.future
    }
}
