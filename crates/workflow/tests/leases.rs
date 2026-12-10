//! Lease fencing conformance for the in-memory and SQLite workflow stores.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use rume_data::persistence::SqliteBackend;
use rume_foundation::time::{TestClock, scope};
use rume_workflow::{
    Advance, Commit, DEFAULT_ADVANCE_LEASE, Engine, Error, InMemoryStore, NewRun, Run, RunId,
    RunStatus, SqlWorkflowStore, Store, StoreError, Workflow,
};
use serde::{Deserialize, Serialize};

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0).single().expect("instant")
}

fn commit(status: RunStatus, lease_token: Option<String>, updated: i64) -> Commit {
    Commit {
        entries: Vec::new(),
        status,
        wake_at: None,
        output: None,
        error: None,
        lease_token,
        updated_at: at(updated),
    }
}

async fn seed(store: &impl Store, id: &str) -> RunId {
    let id = RunId::from(id);
    store
        .create(NewRun {
            id: id.clone(),
            name: "wf".to_string(),
            input: b"{}".to_vec(),
            created_at: at(10),
        })
        .await
        .expect("create");
    id
}

async fn lease_conformance(store: impl Store) {
    let id = seed(&store, "run-1").await;
    let lease = Duration::from_secs(30);

    // Two workers at the same instant: exactly one claims.
    let first = store
        .claim_run(&id, lease, at(100))
        .await
        .expect("claim")
        .expect("first claim");
    assert_eq!(first.leased_until, Some(at(130)));
    let first_token = first.lease_token.expect("token");
    assert!(
        store
            .claim_run(&id, lease, at(100))
            .await
            .expect("claim")
            .is_none(),
        "a held lease cannot be claimed twice"
    );

    // An expired lease is reclaimable with a fresh token.
    assert!(
        store
            .claim_run(&id, lease, at(129))
            .await
            .expect("claim")
            .is_none(),
        "a lease is held until it expires"
    );
    let reclaimed = store
        .claim_run(&id, lease, at(130))
        .await
        .expect("claim")
        .expect("an expired lease is reclaimable");
    let reclaimed_token = reclaimed.lease_token.expect("token");
    assert_ne!(first_token, reclaimed_token);

    // Fencing: a stale token, or no token while leased, cannot commit.
    let stale = store
        .commit(&id, commit(RunStatus::Completed, Some(first_token), 131))
        .await
        .expect_err("a stale token must not commit");
    assert_eq!(stale, StoreError::LeaseLost(id.clone()));

    let missing = store
        .commit(&id, commit(RunStatus::Completed, None, 131))
        .await
        .expect_err("a leased run needs its token");
    assert_eq!(missing, StoreError::LeaseLost(id.clone()));

    // The lease holder commits and the lease is released atomically.
    store
        .commit(
            &id,
            commit(RunStatus::Completed, Some(reclaimed_token), 132),
        )
        .await
        .expect("the lease holder commits");
    let record = store.load(&id).await.expect("load").expect("exists");
    assert_eq!(record.status, RunStatus::Completed);
    assert!(record.lease_token.is_none());
    assert!(record.leased_until.is_none());

    // Terminal runs cannot be claimed.
    assert!(
        store
            .claim_run(&id, lease, at(200))
            .await
            .expect("claim")
            .is_none(),
        "terminal runs cannot be claimed"
    );

    // Cancellation revokes the lease, so an in-flight advance cannot resurrect
    // a cancelled run.
    let cancelled = seed(&store, "run-2").await;
    let holder = store
        .claim_run(&cancelled, lease, at(300))
        .await
        .expect("claim")
        .expect("claimed");
    let holder_token = holder.lease_token.expect("token");
    assert!(
        store
            .cancel(&cancelled, Some("tenant closed".into()))
            .await
            .expect("cancel")
    );
    let err = store
        .commit(
            &cancelled,
            commit(RunStatus::Completed, Some(holder_token), 301),
        )
        .await
        .expect_err("cancellation revokes the lease");
    assert_eq!(err, StoreError::LeaseLost(cancelled.clone()));
    let record = store.load(&cancelled).await.expect("load").expect("exists");
    assert_eq!(record.status, RunStatus::Cancelled);
    assert!(record.lease_token.is_none());
    assert!(record.leased_until.is_none());
}

async fn renew_lease_conformance(store: &impl Store) {
    let id = seed(store, "renew-1").await;
    let lease = Duration::from_secs(30);

    let claimed = store
        .claim_run(&id, lease, at(100))
        .await
        .expect("claim")
        .expect("claimed");
    let token = claimed.lease_token.expect("token");

    // The current holder extends its lease.
    assert!(
        store
            .renew_lease(&id, &token, lease, at(110))
            .await
            .expect("renew")
    );
    let record = store.load(&id).await.expect("load").expect("exists");
    assert_eq!(record.leased_until, Some(at(140)));

    // A stale token cannot renew.
    assert!(
        !store
            .renew_lease(&id, "stale-token", lease, at(111))
            .await
            .expect("renew stale")
    );

    // An expired lease cannot be renewed: another worker may already own it.
    assert!(
        !store
            .renew_lease(&id, &token, lease, at(140))
            .await
            .expect("renew expired")
    );

    let reclaimed = store
        .claim_run(&id, lease, at(140))
        .await
        .expect("claim")
        .expect("reclaimed");
    assert_ne!(reclaimed.lease_token.as_deref(), Some(token.as_str()));
}

#[tokio::test]
async fn in_memory_store_enforces_leases() {
    let store = InMemoryStore::new();
    renew_lease_conformance(&store).await;
    lease_conformance(store).await;
}

#[tokio::test]
async fn sqlite_store_enforces_leases() {
    use rume_data::persistence::{DatabaseBackend, DbValue};

    let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
    let store = SqlWorkflowStore::from_migrated(Arc::clone(&backend))
        .await
        .expect("schema");

    // Why not `renew_lease_conformance`: the SQL store deliberately evaluates
    // lease expiry and the new deadline on the database clock (a skewed caller
    // must neither steal a live lease nor strand an expired one), so
    // caller-supplied instants cannot express expiry. Assert the same contract
    // against the database clock instead.
    let id = seed(&store, "renew-1").await;
    let lease = Duration::from_secs(30);
    let claimed = store
        .claim_run(&id, lease, at(100))
        .await
        .expect("claim")
        .expect("claimed");
    let token = claimed.lease_token.expect("token");
    assert!(
        store
            .renew_lease(&id, &token, lease, at(110))
            .await
            .expect("renew")
    );
    let record = store.load(&id).await.expect("load").expect("exists");
    let renewed = record.leased_until.expect("renewed lease deadline");
    assert!(
        renewed > Utc::now(),
        "renew must extend from the database clock, got {renewed}"
    );
    assert!(
        !store
            .renew_lease(&id, "stale-token", lease, at(111))
            .await
            .expect("renew stale")
    );
    backend
        .execute_params(
            "UPDATE rume_workflow_runs SET leased_until = 0 WHERE id = ?",
            &[DbValue::Text(id.as_str().to_string())],
        )
        .await
        .expect("expire lease");
    assert!(
        !store
            .renew_lease(&id, &token, lease, at(140))
            .await
            .expect("renew expired")
    );
    let reclaimed = store
        .claim_run(&id, lease, at(140))
        .await
        .expect("claim")
        .expect("reclaimed");
    assert_ne!(reclaimed.lease_token.as_deref(), Some(token.as_str()));

    // Claim/commit/cancel conformance against the database clock (the generic
    // `lease_conformance` asserts caller-clock deadlines instead).
    let run = seed(&store, "run-1").await;
    let first = store
        .claim_run(&run, lease, at(100))
        .await
        .expect("claim")
        .expect("first claim");
    assert!(first.leased_until.is_some());
    let first_token = first.lease_token.expect("token");
    assert!(
        store
            .claim_run(&run, lease, at(100))
            .await
            .expect("claim")
            .is_none(),
        "a held lease cannot be claimed twice"
    );
    store
        .commit(&run, commit(RunStatus::Completed, Some(first_token), 132))
        .await
        .expect("commit");
    let record = store.load(&run).await.expect("load").expect("exists");
    assert_eq!(record.status, RunStatus::Completed);
    assert!(record.leased_until.is_none());
    assert!(
        store
            .claim_run(&run, lease, at(200))
            .await
            .expect("claim")
            .is_none(),
        "terminal runs cannot be claimed"
    );

    let cancelled = seed(&store, "run-2").await;
    let holder = store
        .claim_run(&cancelled, lease, at(300))
        .await
        .expect("claim")
        .expect("held");
    let holder_token = holder.lease_token.expect("token");
    assert!(
        store
            .cancel(&cancelled, Some("tenant closed".into()))
            .await
            .expect("cancel")
    );
    let err = store
        .commit(
            &cancelled,
            commit(RunStatus::Completed, Some(holder_token), 301),
        )
        .await
        .expect_err("cancellation revokes the lease");
    assert_eq!(err, StoreError::LeaseLost(cancelled.clone()));

    let expired = seed(&store, "run-3").await;
    let held = store
        .claim_run(&expired, lease, at(400))
        .await
        .expect("claim")
        .expect("held");
    let held_token = held.lease_token.expect("token");
    backend
        .execute_params(
            "UPDATE rume_workflow_runs SET leased_until = 0 WHERE id = ?",
            &[DbValue::Text(expired.as_str().to_string())],
        )
        .await
        .expect("expire lease");
    let reclaimed = store
        .claim_run(&expired, lease, at(401))
        .await
        .expect("claim")
        .expect("expired lease is reclaimable");
    assert_ne!(reclaimed.lease_token.as_deref(), Some(held_token.as_str()));
}

#[derive(Debug, Serialize, Deserialize)]
struct Quick;

impl Workflow for Quick {
    const NAME: &'static str = "quick";
    type Output = u8;

    async fn run(self, _run: &Run) -> Result<u8, Error> {
        Ok(7)
    }
}

// Why: the gate lets the test hold one advance inside a step while a second
// advance runs, without sleeps or timing assumptions.
static GATE: std::sync::LazyLock<(tokio::sync::Notify, tokio::sync::Notify)> =
    std::sync::LazyLock::new(|| (tokio::sync::Notify::new(), tokio::sync::Notify::new()));

#[derive(Debug, Serialize, Deserialize)]
struct Gated;

impl Workflow for Gated {
    const NAME: &'static str = "gated";
    type Output = u8;

    async fn run(self, run: &Run) -> Result<u8, Error> {
        run.step("gate", async {
            GATE.0.notify_one();
            GATE.1.notified().await;
            Ok::<_, Error>(1)
        })
        .await?;
        Ok(2)
    }
}

#[tokio::test]
async fn two_concurrent_advances_claim_once() {
    let engine = Arc::new(Engine::new(InMemoryStore::new()));
    let id = engine.start(&Gated).await.expect("start");

    let first = {
        let engine = Arc::clone(&engine);
        let id = id.clone();
        tokio::spawn(async move { engine.advance::<Gated>(&id).await })
    };
    GATE.0.notified().await;

    let second = engine.advance::<Gated>(&id).await.expect("second advance");
    assert!(
        matches!(
            second,
            Advance::Busy {
                leased_until: Some(_)
            }
        ),
        "the second advance must be busy, got {second:?}"
    );

    GATE.1.notify_one();
    let first = first.await.expect("join the first advance");
    assert_eq!(first.expect("first advance"), Advance::Completed(2));
}

#[tokio::test]
async fn advance_reports_busy_while_a_lease_is_held() {
    let store = InMemoryStore::new();
    let engine = Engine::new(store.clone());
    let clock = Arc::new(TestClock::frozen_at(at(1_000)));
    let id = scope(clock.clone(), async { engine.start(&Quick).await })
        .await
        .expect("start");

    let claimed = store
        .claim_run(&id, DEFAULT_ADVANCE_LEASE, at(1_000))
        .await
        .expect("claim")
        .expect("claimed");
    assert!(claimed.lease_token.is_some());

    let busy = scope(clock.clone(), async { engine.advance::<Quick>(&id).await })
        .await
        .expect("busy is an outcome, not an error");
    assert_eq!(
        busy,
        Advance::Busy {
            leased_until: Some(at(1_300))
        }
    );

    clock.advance(DEFAULT_ADVANCE_LEASE);
    let done = scope(clock.clone(), async { engine.advance::<Quick>(&id).await })
        .await
        .expect("advance after the lease expires");
    assert_eq!(done, Advance::Completed(7));
}
