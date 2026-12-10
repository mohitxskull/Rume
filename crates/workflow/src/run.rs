//! The `Run` handle passed to workflows, with recorded steps and sleeps.

use std::collections::BTreeSet;
use std::future::{Future, IntoFuture};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Serialize, de::DeserializeOwned};

use crate::entry::{Entry, StepStatus};
use crate::error::Error;
use crate::store::{BoxFuture, RunId};

/// Destination for journal entries produced during one advance.
pub(crate) trait RunJournal: Send + Sync {
    /// Persists one entry, fenced on the advance lease.
    fn append<'a>(&'a self, entry: Entry) -> BoxFuture<'a, Result<(), Error>>;
}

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
    /// Recorded journal in execution order.
    recorded: Vec<Entry>,
    /// Next recorded entry expected during replay.
    cursor: Mutex<usize>,
    /// Steps already replayed, to reject duplicates in a corrupt journal.
    replayed_steps: Mutex<BTreeSet<String>>,
    /// First replay divergence, reported by [`Self::finish_replay`].
    divergence: Mutex<Option<String>>,
    /// Per-step commit sink, when the engine supplies one.
    journal: Option<Arc<dyn RunJournal>>,
    /// Entries produced by synchronous APIs and not yet committed.
    pending: Mutex<Vec<Entry>>,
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
            .field(
                "replayed_entries",
                &*self.cursor.lock().unwrap_or_else(|p| p.into_inner()),
            )
            .finish_non_exhaustive()
    }
}

impl Run {
    pub(crate) fn new(id: RunId, now: DateTime<Utc>, recorded: Vec<Entry>) -> Self {
        let seen_steps = recorded
            .iter()
            .filter_map(|entry| match entry {
                Entry::Step { name, .. } => Some(format!("step:{name}")),
                _ => None,
            })
            .collect();
        Self {
            id,
            now,
            recorded,
            cursor: Mutex::new(0),
            replayed_steps: Mutex::new(BTreeSet::new()),
            divergence: Mutex::new(None),
            journal: None,
            pending: Mutex::new(Vec::new()),
            seen_steps: Mutex::new(seen_steps),
            new_entries: Mutex::new(Vec::new()),
            step_depth: AtomicUsize::new(0),
            sleep_index: AtomicU32::new(0),
            suspended: AtomicBool::new(false),
            wake_at: Mutex::new(None),
        }
    }

    /// Attaches a per-step commit sink.
    pub(crate) fn with_journal(mut self, journal: Arc<dyn RunJournal>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Commits entries queued by synchronous APIs (`now`, `uuid`).
    pub(crate) async fn flush_pending(&self) -> Result<(), Error> {
        let pending: Vec<Entry> = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *pending)
        };
        if let Some(journal) = &self.journal {
            for entry in pending {
                journal.append(entry).await?;
            }
        }
        Ok(())
    }

    /// Records an entry and commits it immediately when a sink is attached.
    async fn commit_entry(&self, entry: Entry) -> Result<(), Error> {
        match &self.journal {
            // The journal persisted the entry immediately; committing it again
            // at the end of the advance would duplicate it in the run history.
            Some(journal) => journal.append(entry).await,
            None => {
                self.new_entries
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(entry);
                Ok(())
            }
        }
    }

    /// Run ID.
    pub fn id(&self) -> &RunId {
        &self.id
    }

    /// Fixed current time for this advance.
    ///
    /// Use this instead of `Utc::now()` so replay and tests are deterministic.
    /// During replay the journaled value is returned, so a workflow's clock
    /// reading cannot change between the original execution and replay.
    pub fn now(&self) -> DateTime<Utc> {
        match self.next_kind() {
            Some("now") => match self.take_recorded("now", "now") {
                Ok(Some(Entry::Now { timestamp_ms })) => {
                    DateTime::from_timestamp_millis(timestamp_ms).unwrap_or(self.now)
                }
                _ => self.now,
            },
            // Legacy journals predate `Now` entries: keep the advance clock
            // without inserting a new entry in the middle of a replay.
            Some(_) => self.now,
            None => {
                if self.replay_has_diverged() {
                    return self.now;
                }
                self.push_entry(Entry::Now {
                    timestamp_ms: self.now.timestamp_millis(),
                });
                self.now
            }
        }
    }

    /// Returns a random UUID, journaled so replay observes the same value.
    pub fn uuid(&self) -> String {
        match self.next_kind() {
            Some("uuid") => match self.take_recorded("uuid", "uuid") {
                Ok(Some(Entry::Uuid { value })) => value,
                _ => rume_foundation::id::uuid_v4().to_string(),
            },
            Some(_) => rume_foundation::id::uuid_v4().to_string(),
            None => {
                if self.replay_has_diverged() {
                    return rume_foundation::id::uuid_v4().to_string();
                }
                let value = rume_foundation::id::uuid_v4().to_string();
                self.push_entry(Entry::Uuid {
                    value: value.clone(),
                });
                value
            }
        }
    }

    /// Records a missing journal tail when replay already started.
    fn replay_has_diverged(&self) -> bool {
        let cursor = *self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        // A crash at a step boundary looks exactly like a workflow that wants to
        // continue: once the whole journal is replayed, requesting a new entry is
        // the normal resume path. A genuinely changed workflow is still caught by
        // `take_recorded` (order/key mismatch) and `finish_replay` (unconsumed tail).
        if cursor >= self.recorded.len() {
            return false;
        }
        let mut divergence = self.divergence.lock().unwrap_or_else(|p| p.into_inner());
        if divergence.is_none() {
            *divergence = Some(format!(
                "workflow requested a new entry after replaying {cursor} recorded entries"
            ));
        }
        true
    }

    fn next_kind(&self) -> Option<&'static str> {
        let cursor = *self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        self.recorded.get(cursor).map(Entry::kind)
    }

    /// Consumes the next recorded entry, failing closed on any order or key change.
    fn take_recorded(&self, kind: &str, key: &str) -> Result<Option<Entry>, Error> {
        let mut cursor = self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = self.recorded.get(*cursor) else {
            drop(cursor);
            if self.replay_has_diverged() {
                return Err(Error::NonDeterministic(
                    "workflow requested a new entry after the recorded journal ended".to_string(),
                ));
            }
            return Ok(None);
        };
        if entry.kind() != kind || entry.key() != key {
            return Err(Error::NonDeterministic(format!(
                "expected {kind} '{key}' at sequence {}, found {} '{}'",
                *cursor,
                entry.kind(),
                entry.key()
            )));
        }
        let entry = entry.clone();
        *cursor += 1;
        Ok(Some(entry))
    }

    /// Fails when replay stopped before consuming the whole journal (inserted or
    /// deleted entries, or a branch that no longer executes a recorded step).
    pub fn finish_replay(&self) -> Result<(), Error> {
        if let Some(message) = self
            .divergence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Err(Error::NonDeterministic(message));
        }
        let cursor = *self.cursor.lock().unwrap_or_else(|p| p.into_inner());
        if cursor == self.recorded.len() {
            Ok(())
        } else {
            Err(Error::NonDeterministic(format!(
                "{} recorded entries were not replayed",
                self.recorded.len() - cursor
            )))
        }
    }

    /// Executes `work` once and records its result under `name`.
    ///
    /// On replay, the recorded result is returned without polling `work`.
    /// Pass a lazy future (an `async` block or `async fn` call), never an
    /// already-spawned task.
    pub fn step<'w, T, F>(&'w self, name: impl Into<String>, work: F) -> StepBuilder<'w, T>
    where
        T: Serialize + DeserializeOwned + Send + 'w,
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
        self.flush_pending().await?;
        if self.step_depth.load(Ordering::SeqCst) > 0 {
            return Err(Error::NonDeterministic("sleep inside a step".to_string()));
        }
        if let Some(err) = self.current_suspension() {
            return Err(err);
        }

        let index = self.sleep_index.fetch_add(1, Ordering::SeqCst) + 1;
        let key = format!("sleep:{index}");

        match self.take_recorded("sleep", &key)? {
            Some(Entry::Sleep {
                wake_at: recorded, ..
            }) => {
                if self.now >= recorded {
                    Ok(())
                } else {
                    Err(self.suspend(recorded))
                }
            }
            Some(other) => Err(Error::NonDeterministic(format!(
                "recorded entry '{}' is not a sleep",
                other.key()
            ))),
            None => {
                self.record_completed(Entry::sleep(index, wake_at)).await?;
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
        if self.journal.is_some() {
            // Flushed through the journal before the next step; never also
            // committed at the end of the advance.
            self.pending
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(entry);
        } else {
            self.new_entries
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(entry);
        }
    }

    /// Commits one step/sleep entry at the moment it completes.
    async fn record_completed(&self, entry: Entry) -> Result<(), Error> {
        self.flush_pending().await?;
        self.commit_entry(entry).await
    }

    /// Suspension recorded by a step or sleep, if any.
    pub(crate) fn suspension(&self) -> Option<Error> {
        self.current_suspension()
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
        T: Serialize + DeserializeOwned + Send,
        F: Future<Output = Result<T, Error>> + Send,
    {
        self.flush_pending().await?;
        if let Some(err) = self.current_suspension() {
            return Err(err);
        }

        let key = format!("step:{name}");
        if let Some(entry) = self.take_recorded("step", &key)? {
            let mut replayed = self
                .replayed_steps
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !replayed.insert(name.clone()) {
                return Err(Error::NonDeterministic(format!(
                    "duplicate recorded step '{name}'"
                )));
            }
            drop(replayed);
            return replay_step(&name, &entry);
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
                self.record_completed(Entry::completed_step(name, output))
                    .await?;
            }
            Err(err) if err.is_suspended() => return Err(err.clone()),
            Err(err) => {
                self.record_completed(Entry::failed_step(name, err.to_string()))
                    .await?;
            }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::TimeZone;

    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0)
            .single()
            .expect("valid timestamp")
    }

    fn completed(name: &str) -> Entry {
        Entry::completed_step(name, serde_json::to_vec(&1u32).unwrap())
    }

    #[derive(Clone, Default)]
    struct RecordingJournal {
        entries: Arc<Mutex<Vec<Entry>>>,
    }

    impl RecordingJournal {
        fn kinds(&self) -> Vec<&'static str> {
            self.entries
                .lock()
                .unwrap()
                .iter()
                .map(Entry::kind)
                .collect()
        }
    }

    impl RunJournal for RecordingJournal {
        fn append<'a>(&'a self, entry: Entry) -> BoxFuture<'a, Result<(), Error>> {
            Box::pin(async move {
                self.entries.lock().unwrap().push(entry);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn each_completed_step_and_sleep_is_committed_to_the_journal() {
        let journal = RecordingJournal::default();
        let run = Run::new(RunId::from("run-journal"), at(100), Vec::new())
            .with_journal(Arc::new(journal.clone()));

        run.step("a", async { Ok(1u32) }).await.unwrap();
        run.step("b", async { Ok(2u32) }).await.unwrap();
        assert!(run.sleep(Duration::from_secs(1)).await.is_err());

        assert_eq!(journal.kinds(), ["step", "step", "sleep"]);
        let keys: Vec<String> = journal
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(Entry::key)
            .collect();
        assert_eq!(keys, ["step:a", "step:b", "sleep:1"]);
    }

    #[tokio::test]
    async fn now_is_committed_before_the_next_step() {
        let journal = RecordingJournal::default();
        let run = Run::new(RunId::from("run-now-journal"), at(100), Vec::new())
            .with_journal(Arc::new(journal.clone()));

        let _ = run.now();
        assert!(journal.kinds().is_empty(), "sync API defers until flush");
        run.step("a", async { Ok(1u32) }).await.unwrap();
        assert_eq!(journal.kinds(), ["now", "step"]);
    }

    #[tokio::test]
    async fn a_lost_lease_fails_the_step_instead_of_running_more_work() {
        struct LostLease;

        impl RunJournal for LostLease {
            fn append<'a>(&'a self, _entry: Entry) -> BoxFuture<'a, Result<(), Error>> {
                Box::pin(async { Err(Error::Store("lease lost".to_string())) })
            }
        }

        let run = Run::new(RunId::from("run-lost"), at(100), Vec::new())
            .with_journal(Arc::new(LostLease));
        let err = run.step("a", async { Ok(1u32) }).await.unwrap_err();
        assert!(matches!(err, Error::Store(_)), "{err:?}");
    }

    #[tokio::test]
    async fn run_now_returns_identical_timestamp_across_sleep_and_replay() {
        let id = RunId::from("run-now");
        let run = Run::new(id.clone(), at(100), Vec::new());
        let first = run.now();
        assert!(run.sleep(Duration::from_secs(5)).await.is_err());
        let journal = run.take_new_entries();
        assert_eq!(
            journal.iter().map(Entry::kind).collect::<Vec<_>>(),
            ["now", "sleep"]
        );

        // Replay with a wildly different advance clock: the journaled value wins.
        let replay = Run::new(id, at(10_000), journal);
        assert_eq!(replay.now(), first);
        replay.sleep(Duration::from_secs(5)).await.unwrap();
        assert!(replay.finish_replay().is_ok());
    }

    #[tokio::test]
    async fn reordered_recorded_steps_fail_as_non_deterministic() {
        let run = Run::new(
            RunId::from("run-reorder"),
            at(100),
            vec![completed("a"), completed("b")],
        );
        let err = run
            .step("b", async { Ok::<u32, Error>(1) })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NonDeterministic(_)), "{err:?}");
    }

    #[tokio::test]
    async fn inserted_recorded_step_fails_as_non_deterministic() {
        let run = Run::new(
            RunId::from("run-insert"),
            at(100),
            vec![completed("a"), completed("x"), completed("b")],
        );
        run.step("a", async { Ok(1u32) }).await.unwrap();
        let err = run.step("b", async { Ok(1u32) }).await.unwrap_err();
        assert!(matches!(err, Error::NonDeterministic(_)), "{err:?}");
    }

    #[tokio::test]
    async fn new_step_after_recorded_journal_is_a_valid_resume() {
        // A crash at a step boundary and a workflow that appends a step are
        // indistinguishable, so the new step runs (at-least-once) instead of
        // stranding the run.
        let run = Run::new(RunId::from("run-resume"), at(100), vec![completed("a")]);
        run.step("a", async { Ok(1u32) }).await.unwrap();
        run.step("b", async { Ok(2u32) }).await.unwrap();
        run.finish_replay().expect("the whole journal was replayed");
    }

    #[tokio::test]
    async fn removed_recorded_step_fails_as_non_deterministic() {
        // The workflow stopped before consuming the journal tail: a real change.
        let run = Run::new(
            RunId::from("run-remove"),
            at(100),
            vec![completed("a"), completed("b")],
        );
        run.step("a", async { Ok(1u32) }).await.unwrap();
        let err = run.finish_replay().unwrap_err();
        assert!(matches!(err, Error::NonDeterministic(_)), "{err:?}");
    }

    #[tokio::test]
    async fn duplicate_recorded_step_fails_as_non_deterministic() {
        let run = Run::new(
            RunId::from("run-duplicate"),
            at(100),
            vec![completed("a"), completed("a")],
        );
        run.step("a", async { Ok(1u32) }).await.unwrap();
        let err = run.step("a", async { Ok(1u32) }).await.unwrap_err();
        assert!(matches!(err, Error::NonDeterministic(_)), "{err:?}");
    }
}
