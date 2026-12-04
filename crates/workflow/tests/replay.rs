//! Replay, suspension, determinism, and failure tests for the workflow core.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use rume_foundation::time::{TestClock, scope};
use rume_workflow::{Advance, Engine, Error, InMemoryStore, Run, RunStatus, Workflow};
use serde::{Deserialize, Serialize};

fn clock() -> Arc<TestClock> {
    Arc::new(TestClock::frozen_at(
        Utc.timestamp_opt(1_700_000_000, 0)
            .single()
            .expect("instant"),
    ))
}

static CHARGES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct Checkout {
    order_id: u64,
}

impl Workflow for Checkout {
    const NAME: &'static str = "checkout";
    type Output = String;

    async fn run(self, run: &Run) -> Result<String, Error> {
        let receipt = run
            .step("charge", async {
                CHARGES.fetch_add(1, Ordering::SeqCst);
                Ok::<_, Error>(format!("receipt-{}", self.order_id))
            })
            .await?;

        run.sleep(Duration::from_secs(3600)).await?;

        run.step("ship", async {
            Ok::<_, Error>(format!("shipped-{receipt}"))
        })
        .await
    }
}

#[tokio::test]
async fn recorded_steps_are_replayed_not_reexecuted() {
    CHARGES.store(0, Ordering::SeqCst);
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();

    let id = scope(clock.clone(), async {
        engine.start(&Checkout { order_id: 7 }).await
    })
    .await
    .expect("start");

    let first = scope(clock.clone(), async {
        engine.advance::<Checkout>(&id).await
    })
    .await
    .expect("first advance");
    assert!(matches!(first, Advance::Suspended { .. }));
    assert_eq!(CHARGES.load(Ordering::SeqCst), 1);

    clock.advance(Duration::from_secs(3600));
    let second = scope(clock.clone(), async {
        engine.advance::<Checkout>(&id).await
    })
    .await
    .expect("second advance");
    assert_eq!(second, Advance::Completed("shipped-receipt-7".to_string()));
    assert_eq!(
        CHARGES.load(Ordering::SeqCst),
        1,
        "the charge step must not run again during replay"
    );

    let third = scope(clock.clone(), async {
        engine.advance::<Checkout>(&id).await
    })
    .await
    .expect("third advance");
    assert_eq!(third, Advance::AlreadyFinished(RunStatus::Completed));
}

#[derive(Debug, Serialize, Deserialize)]
struct Napper;

impl Workflow for Napper {
    const NAME: &'static str = "napper";
    type Output = u8;

    async fn run(self, run: &Run) -> Result<u8, Error> {
        run.sleep(Duration::from_secs(10)).await?;
        Ok(1)
    }
}

#[tokio::test]
async fn sleep_resuspends_until_the_wake_time() {
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();
    let id = scope(clock.clone(), async { engine.start(&Napper).await })
        .await
        .expect("start");

    let first = scope(clock.clone(), async { engine.advance::<Napper>(&id).await })
        .await
        .expect("first");
    assert!(matches!(first, Advance::Suspended { wake_at: Some(_) }));

    let second = scope(clock.clone(), async { engine.advance::<Napper>(&id).await })
        .await
        .expect("second");
    assert!(
        matches!(second, Advance::Suspended { .. }),
        "the sleep must suspend again without time advancing"
    );

    clock.advance(Duration::from_secs(10));
    let third = scope(clock.clone(), async { engine.advance::<Napper>(&id).await })
        .await
        .expect("third");
    assert_eq!(third, Advance::Completed(1));
}

static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct Flaky;

impl Workflow for Flaky {
    const NAME: &'static str = "flaky";
    type Output = u8;

    async fn run(self, run: &Run) -> Result<u8, Error> {
        let result = run
            .step("flaky", async {
                ATTEMPTS.fetch_add(1, Ordering::SeqCst);
                Err::<u8, _>(Error::msg("boom"))
            })
            .await;

        assert!(result.is_err(), "the workflow handles the failure");
        run.sleep(Duration::from_secs(5)).await?;
        Ok(9)
    }
}

#[tokio::test]
async fn failed_steps_replay_their_recorded_error() {
    ATTEMPTS.store(0, Ordering::SeqCst);
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();
    let id = scope(clock.clone(), async { engine.start(&Flaky).await })
        .await
        .expect("start");

    scope(clock.clone(), async { engine.advance::<Flaky>(&id).await })
        .await
        .expect("first suspends");
    assert_eq!(ATTEMPTS.load(Ordering::SeqCst), 1);

    clock.advance(Duration::from_secs(5));
    let done = scope(clock.clone(), async { engine.advance::<Flaky>(&id).await })
        .await
        .expect("second completes");
    assert_eq!(done, Advance::Completed(9));
    assert_eq!(
        ATTEMPTS.load(Ordering::SeqCst),
        1,
        "the failed step must replay its error instead of running again"
    );
}

#[derive(Debug, Serialize, Deserialize)]
struct Duplicate;

impl Workflow for Duplicate {
    const NAME: &'static str = "duplicate";
    type Output = ();

    async fn run(self, run: &Run) -> Result<(), Error> {
        run.step("same", async { Ok::<_, Error>(1) }).await?;
        run.step("same", async { Ok::<_, Error>(2) }).await?;
        Ok(())
    }
}

#[tokio::test]
async fn duplicate_step_names_are_rejected() {
    let engine = Engine::new(InMemoryStore::new());
    let err = engine
        .start_and_advance(Duplicate)
        .await
        .expect_err("duplicate step names must fail");
    assert!(err.to_string().contains("duplicate step name"), "{err}");
}

#[derive(Debug, Serialize, Deserialize)]
struct Nested;

impl Workflow for Nested {
    const NAME: &'static str = "nested";
    type Output = u8;

    async fn run(self, run: &Run) -> Result<u8, Error> {
        run.step("outer", async {
            run.step("inner", async { Ok::<_, Error>(1u8) }).await?;
            Ok::<_, Error>(2u8)
        })
        .await
    }
}

#[tokio::test]
async fn nested_steps_are_rejected() {
    let engine = Engine::new(InMemoryStore::new());
    let err = engine
        .start_and_advance(Nested)
        .await
        .expect_err("nested steps must fail");
    assert!(err.to_string().contains("nested step"), "{err}");
}

#[derive(Debug, Serialize, Deserialize)]
struct Branch;

impl Workflow for Branch {
    const NAME: &'static str = "branch";
    type Output = String;

    async fn run(self, run: &Run) -> Result<String, Error> {
        let n = run.step("n", async { Ok::<_, Error>(2u8) }).await?;
        let label = if n > 1 {
            run.step("many", async { Ok::<_, Error>("many".to_string()) })
                .await?
        } else {
            run.step("few", async { Ok::<_, Error>("few".to_string()) })
                .await?
        };
        run.sleep(Duration::from_secs(60)).await?;
        Ok(label)
    }
}

#[tokio::test]
async fn branching_on_recorded_results_is_stable_across_replays() {
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();
    let id = scope(clock.clone(), async { engine.start(&Branch).await })
        .await
        .expect("start");

    scope(clock.clone(), async { engine.advance::<Branch>(&id).await })
        .await
        .expect("suspends");

    let record = engine.store().record(&id).expect("record");
    let keys = record
        .entries
        .iter()
        .map(|entry| entry.key())
        .collect::<Vec<_>>();
    assert!(keys.contains(&"step:n".to_string()));
    assert!(keys.contains(&"step:many".to_string()));
    assert!(!keys.contains(&"step:few".to_string()));

    clock.advance(Duration::from_secs(60));
    let done = scope(clock.clone(), async { engine.advance::<Branch>(&id).await })
        .await
        .expect("completes");
    assert_eq!(done, Advance::Completed("many".to_string()));
}

#[derive(Debug, Serialize, Deserialize)]
struct NowProbe;

impl Workflow for NowProbe {
    const NAME: &'static str = "now-probe";
    type Output = i64;

    async fn run(self, run: &Run) -> Result<i64, Error> {
        Ok(run.now().timestamp())
    }
}

#[tokio::test]
async fn run_now_is_the_scoped_clock() {
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();
    let expected = clock.now().timestamp();

    let id = scope(clock.clone(), async { engine.start(&NowProbe).await })
        .await
        .expect("start");
    let done = scope(clock.clone(), async {
        engine.advance::<NowProbe>(&id).await
    })
    .await
    .expect("advance");
    assert_eq!(done, Advance::Completed(expected));
}

#[derive(Debug, Serialize, Deserialize)]
struct FailFast;

impl Workflow for FailFast {
    const NAME: &'static str = "fail-fast";
    type Output = ();

    async fn run(self, run: &Run) -> Result<(), Error> {
        run.step("boom", async { Err::<(), _>(Error::msg("kaput")) })
            .await?;
        Ok(())
    }
}

#[tokio::test]
async fn failure_is_committed_with_entries_and_error() {
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();
    let id = scope(clock.clone(), async { engine.start(&FailFast).await })
        .await
        .expect("start");

    let err = scope(clock.clone(), async {
        engine.advance::<FailFast>(&id).await
    })
    .await
    .expect_err("must fail");
    assert!(err.to_string().contains("kaput"), "{err}");

    let record = engine.store().record(&id).expect("record");
    assert_eq!(record.status, RunStatus::Failed);
    assert!(record.error.unwrap_or_default().contains("kaput"));
    assert_eq!(record.entries.len(), 1);
    assert_eq!(record.entries[0].key(), "step:boom");
}

#[derive(Debug, Serialize, Deserialize)]
struct IgnoresSuspend;

impl Workflow for IgnoresSuspend {
    const NAME: &'static str = "ignores-suspend";
    type Output = u8;

    async fn run(self, run: &Run) -> Result<u8, Error> {
        let _ = run.sleep(Duration::from_secs(10)).await;
        run.step("after", async { Ok::<_, Error>(1u8) }).await
    }
}

#[tokio::test]
async fn suspension_is_sticky_even_if_the_workflow_swallows_it() {
    let engine = Engine::new(InMemoryStore::new());
    let clock = clock();
    let id = scope(clock.clone(), async { engine.start(&IgnoresSuspend).await })
        .await
        .expect("start");

    let outcome = scope(clock.clone(), async {
        engine.advance::<IgnoresSuspend>(&id).await
    })
    .await
    .expect("advance");
    assert!(matches!(outcome, Advance::Suspended { .. }));

    let record = engine.store().record(&id).expect("record");
    assert_eq!(
        record
            .entries
            .iter()
            .map(|entry| entry.key())
            .collect::<Vec<_>>(),
        ["sleep:1"],
        "no step may run after a suspension"
    );
}

#[tokio::test]
async fn advancing_an_unknown_run_is_a_store_error() {
    let engine = Engine::new(InMemoryStore::new());
    let err = engine
        .advance::<Napper>(&rume_workflow::RunId::from("missing"))
        .await
        .expect_err("must fail");
    assert!(matches!(err, Error::Store(_)), "{err}");
}
