//! `dst_workflow_crash_clock_skew_and_recovery`: a crash between two steps,
//! replay under a skewed clock, and durable-step guarantees on `InMemoryStore`.
//!
//! Invariants:
//! - a step whose entry is already journaled never re-runs while recovering
//!   (its side effect executes exactly once);
//! - retrying under a ±300s skewed clock never loses the journaled step;
//! - a divergent replay fails closed instead of silently re-executing steps.
//!
//! Note: resuming a run *after* a successful step currently fails closed with
//! `NonDeterministic`, because a changed workflow and a crashed one are
//! indistinguishable at replay time. The run therefore stays parked for
//! operator recovery; asserting automatic recovery would require a design
//! change to the replay contract.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use rume::workflow::{Engine, Error, InMemoryStore, Run, RunStatus, Store, Workflow};

use super::fault_injector::FaultInjector;

static FIRST_STEP_RUNS: AtomicUsize = AtomicUsize::new(0);
static FAIL_SECOND: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct CrashyWorkflow;

impl Workflow for CrashyWorkflow {
    const NAME: &'static str = "dst-crashy";
    type Output = String;

    async fn run(self, run: &Run) -> Result<String, Error> {
        // Why: `now()` is called outside the step so the journaled `Now` entry is
        // consumed again on replay (a call inside the step body would not re-execute).
        let now_before_step = run.now().to_rfc3339();
        let first_now = run
            .step("first", async {
                FIRST_STEP_RUNS.fetch_add(1, Ordering::SeqCst);
                Ok(now_before_step)
            })
            .await?;

        run.step("second", async {
            if FAIL_SECOND.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(Error::msg("simulated crash in step 2"));
            }
            Ok(())
        })
        .await?;

        Ok(first_now)
    }
}

pub fn run(seed: u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("dst runtime");
    rt.block_on(async move {
        let mut faults = FaultInjector::new(seed);
        FIRST_STEP_RUNS.store(0, Ordering::SeqCst);
        FAIL_SECOND.store(0, Ordering::SeqCst);

        let engine = Engine::new(InMemoryStore::new());
        let id = engine.start(&CrashyWorkflow).await.expect("start");

        // Crash inside step 2: step 1 is already durable.
        let crashed = engine.advance::<CrashyWorkflow>(&id).await;
        assert!(crashed.is_err(), "seed {seed}: step 2 was expected to fail");
        assert_eq!(
            FIRST_STEP_RUNS.load(Ordering::SeqCst),
            1,
            "seed {seed}: the first step must run exactly once"
        );
        assert_eq!(
            engine.store().record(&id).expect("record").status,
            RunStatus::Failed
        );

        // Retry under a heavily skewed ambient clock (a node with a bad clock).
        let skew_ms = faults.clock_skew_ms();
        let skewed = rume::TestClock::frozen_at(
            chrono::DateTime::from_timestamp_millis(
                chrono::Utc::now()
                    .timestamp_millis()
                    .saturating_add(skew_ms),
            )
            .unwrap_or_default(),
        );
        assert!(engine.store().retry(&id).await.expect("retry"));
        let advance = rume_foundation::time::scope(Arc::new(skewed), async {
            engine.advance::<CrashyWorkflow>(&id).await
        })
        .await;

        // Fail closed on divergence: the recorded prefix is never re-executed.
        assert!(
            matches!(&advance, Err(Error::NonDeterministic(_))),
            "seed {seed}: expected a fail-closed replay, got {advance:?}"
        );
        assert_eq!(
            FIRST_STEP_RUNS.load(Ordering::SeqCst),
            1,
            "seed {seed}: replayed step ran again after the crash"
        );
    });
}
