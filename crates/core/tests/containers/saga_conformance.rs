//! Live Saga CAS/fencing conformance (T-ADD-05).
//!
//! Owned by a single task so parallel work never edits the same container file.
//!
//! These mirror the SQLite unit tests in
//! `crates/workflow/src/saga/coordinator/sql_store.rs` against a real PostgreSQL
//! backend: atomic claim acquisition, stale claim-token fencing, lease expiry
//! takeover, incomplete-saga recovery, and forward-handle reconciliation.
//!
//! Tenant scoping: the `rume_sagas` schema has no tenant column (`saga_id` is the
//! primary key), so the store itself is not tenant-aware. Tenant isolation is a
//! deployment concern (one database/schema per tenant), which the last test
//! exercises at that boundary.

#![cfg(feature = "postgres")]

use std::sync::Arc;

use rume::persistence::migration::Migrator;
use rume::persistence::pool::DatabasePool;
use rume::persistence::postgres::PostgresBackend;
use rume::persistence::{DatabaseBackend, DbValue, SqlDialect};
use rume::saga::{SagaRecord, SagaStatus, SagaStore, SqlSagaStore, saga_migrations};

use crate::common;

/// Applies the saga schema migrations to `pool`.
async fn migrate_saga_schema(pool: &DatabasePool<PostgresBackend>) {
    Migrator::new()
        .add_migrations(saga_migrations(SqlDialect::Postgres))
        .run_pending_backend(pool.backend())
        .await
        .expect("apply saga migrations");
}

/// Spins up an isolated PostgreSQL database, applies the saga schema, and
/// returns a `SqlSagaStore` over its backend.
async fn setup(max_connections: u32) -> (DatabasePool<PostgresBackend>, SqlSagaStore) {
    let (_db_name, pool) = common::containers::create_isolated_postgres_pool(max_connections).await;
    migrate_saga_schema(&pool).await;
    // Why: `SqlSagaStore::from_database_backend` wraps the backend in an `Arc`
    // internally; `Arc<PostgresBackend>` does not implement `DatabaseBackend`, so
    // pass a clone of the `Clone` backend instead.
    let store = SqlSagaStore::from_database_backend(pool.backend().clone());
    (pool, store)
}

fn pending_record(saga_id: &str) -> SagaRecord {
    SagaRecord {
        saga_id: saga_id.into(),
        saga_name: "order_flow".into(),
        status: SagaStatus::Pending,
        completed_steps: Vec::new(),
        compensated_steps: Vec::new(),
        updated_at: 100,
        version: 1,
        tenant_id: None,
    }
}

/// Two concurrent claims on the same saga: exactly one wins, and any foreign
/// (stale) claim token is rejected for renew and CAS.
#[tokio::test]
async fn concurrent_claims_have_exactly_one_winner_and_fence_the_loser() {
    const SAGA_ID: &str = "saga-concurrent-claim";
    let (_pool, store) = setup(8).await;
    store
        .save_record_cas(&pending_record(SAGA_ID), 0)
        .await
        .expect("insert pending saga");

    let (first, second) = tokio::join!(
        store.try_acquire_execution(SAGA_ID),
        store.try_acquire_execution(SAGA_ID),
    );

    let winner_token = match (first, second) {
        (Ok(token), Err(_)) | (Err(_), Ok(token)) => token,
        (Ok(_), Ok(_)) => panic!("both concurrent claims succeeded; mutual exclusion violated"),
        (Err(a), Err(b)) => panic!("both concurrent claims failed: {a:?} / {b:?}"),
    };

    // The winner still holds a live lease and can renew it.
    assert!(
        store
            .renew_execution(SAGA_ID, &winner_token)
            .await
            .expect("winner renew"),
        "winning claimant must be able to renew its lease"
    );

    // A token the winner never held (what the loser would have had) is rejected.
    let stale_token = "00000000-0000-0000-0000-000000000000";
    assert!(
        !store
            .renew_execution(SAGA_ID, stale_token)
            .await
            .expect("stale renew returns Ok(false)"),
        "stale claim token must not renew"
    );

    let mut next = pending_record(SAGA_ID);
    next.status = SagaStatus::Running {
        current_step: "step_1".into(),
    };
    next.version = 2;
    assert!(
        store
            .save_record_cas_with_claim(&next, 1, Some(stale_token))
            .await
            .is_err(),
        "stale claim token must be rejected for CAS"
    );
    store
        .save_record_cas_with_claim(&next, 1, Some(&winner_token))
        .await
        .expect("winning claimant CAS succeeds");
}

/// A claim token is fenced out as soon as another worker takes over the claim
/// (release + re-acquire): it can no longer renew or commit a CAS write.
#[tokio::test]
async fn superseded_claim_token_is_rejected_for_renew_and_cas() {
    const SAGA_ID: &str = "saga-superseded-token";
    let (_pool, store) = setup(4).await;
    let rec = pending_record(SAGA_ID);
    store.save_record_cas(&rec, 0).await.expect("insert");

    let token_a = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker A acquires claim");
    assert!(
        store
            .renew_execution(SAGA_ID, &token_a)
            .await
            .expect("worker A renews"),
        "active claimant renews"
    );

    store
        .release_execution(SAGA_ID, &token_a)
        .await
        .expect("worker A releases");
    let token_b = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker B acquires claim");
    assert_ne!(token_a, token_b, "each claim must mint a fresh token");

    let mut next = rec.clone();
    next.status = SagaStatus::Running {
        current_step: "step_1".into(),
    };
    next.version = 2;
    assert!(
        store
            .save_record_cas_with_claim(&next, 1, Some(&token_a))
            .await
            .is_err(),
        "superseded worker A must not commit CAS"
    );
    assert!(
        !store
            .renew_execution(SAGA_ID, &token_a)
            .await
            .expect("superseded renew returns Ok(false)"),
        "superseded worker A must not renew"
    );

    store
        .save_record_cas_with_claim(&next, 1, Some(&token_b))
        .await
        .expect("current claimant worker B commits CAS");

    let loaded = store
        .load_record(SAGA_ID)
        .await
        .expect("load")
        .expect("record exists");
    assert_eq!(loaded.version, 2);
}

/// Once a claim lease expires, a second worker can take over, and the original
/// token can no longer renew or mutate the record.
#[tokio::test]
async fn expired_claim_lease_allows_takeover_and_fences_original_token() {
    const SAGA_ID: &str = "saga-lease-expiry";
    let (pool, store) = setup(4).await;
    let rec = pending_record(SAGA_ID);
    store.save_record_cas(&rec, 0).await.expect("insert");

    let token_a = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker A acquires claim");

    // Why: expire the lease deterministically on the stored row instead of
    // sleeping past a short wall-clock TTL (the acquire/renew SQL compares
    // `claim_expires_at` against the database clock).
    pool.backend()
        .execute_params(
            "UPDATE rume_sagas SET claim_expires_at = 0 WHERE saga_id = $1",
            &[DbValue::Text(SAGA_ID.to_string())],
        )
        .await
        .expect("expire claim lease");

    let token_b = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker B takes over expired claim");
    assert_ne!(token_a, token_b);

    assert!(
        !store
            .renew_execution(SAGA_ID, &token_a)
            .await
            .expect("expired renew returns Ok(false)"),
        "expired claimant must not renew"
    );

    let mut next = rec.clone();
    next.status = SagaStatus::Running {
        current_step: "step_1".into(),
    };
    next.version = 2;
    assert!(
        store
            .save_record_cas_with_claim(&next, 1, Some(&token_a))
            .await
            .is_err(),
        "expired claimant must not commit CAS"
    );

    assert!(
        store
            .renew_execution(SAGA_ID, &token_b)
            .await
            .expect("new claimant renews"),
        "new claimant holds a live lease"
    );
    store
        .save_record_cas_with_claim(&next, 1, Some(&token_b))
        .await
        .expect("new claimant commits CAS");
}

/// CAS version fencing, persistence across store instances, and
/// `list_incomplete` filtering of terminal sagas.
#[tokio::test]
async fn incomplete_saga_recovery_lists_and_loads_authoritative_record() {
    const SAGA_ID: &str = "saga-incomplete";
    let (pool, store) = setup(4).await;

    let rec1 = SagaRecord {
        saga_id: SAGA_ID.into(),
        saga_name: "order_flow".into(),
        status: SagaStatus::Running {
            current_step: "reserve".into(),
        },
        completed_steps: Vec::new(),
        compensated_steps: Vec::new(),
        updated_at: 100,
        version: 1,
        tenant_id: None,
    };
    store
        .save_record_cas(&rec1, 0)
        .await
        .expect("initial insert with expected_version=0");

    // Duplicate insert with expected_version=0 must fail CAS.
    assert!(store.save_record_cas(&rec1, 0).await.is_err());

    // Stale version update must fail CAS.
    let mut rec2 = rec1.clone();
    rec2.completed_steps.push("reserve".into());
    rec2.version = 2;
    assert!(store.save_record_cas(&rec2, 99).await.is_err());

    // Correct expected_version=1 succeeds.
    store
        .save_record_cas(&rec2, 1)
        .await
        .expect("cas update with expected_version=1");

    // Persistence across store instances over the same backend.
    let store2 = SqlSagaStore::from_database_backend(pool.backend().clone());
    let loaded = store2
        .load_record(SAGA_ID)
        .await
        .expect("load_record")
        .expect("record should exist");
    assert_eq!(loaded.version, 2);
    assert_eq!(loaded.completed_steps, vec!["reserve".to_string()]);

    // A terminal saga must not appear in the incomplete recovery set.
    let done = SagaRecord {
        saga_id: "saga-done".into(),
        saga_name: "order_flow".into(),
        status: SagaStatus::Success,
        completed_steps: vec!["reserve".into()],
        compensated_steps: Vec::new(),
        updated_at: 101,
        version: 1,
        tenant_id: None,
    };
    store2.save_record_cas(&done, 0).await.expect("insert done");

    let incomplete = store2.list_incomplete().await.expect("list_incomplete");
    assert_eq!(incomplete.len(), 1);
    assert_eq!(incomplete[0].saga_id, SAGA_ID);
}

/// A stale `version == 0 && Forward` recovery handle reconciles against the
/// authoritative PostgreSQL record instead of failing CAS forever.
#[tokio::test]
async fn forward_recovery_reconciles_stale_version_zero_handle() {
    use rume::saga::{Saga, SagaRecoveryPhase};

    const SAGA_ID: &str = "saga-v0-forward";
    let (_pool, store) = setup(8).await;
    let store_arc: Arc<dyn SagaStore> = Arc::new(store.clone());

    // Persist a saga at version 2 with step_1 completed and currently Running.
    let v1 = pending_record(SAGA_ID);
    store.save_record_cas(&v1, 0).await.expect("insert v1");
    let v2 = SagaRecord {
        status: SagaStatus::Running {
            current_step: "step_2".into(),
        },
        completed_steps: vec!["step_1".into()],
        version: 2,
        tenant_id: None,
        ..v1
    };
    store.save_record_cas(&v2, 1).await.expect("update v2");

    // Worker A holds the claim, so worker B's `resume_recoverable` fails claim
    // acquisition and yields a stale `version == 0 && Forward` handle.
    let worker_a_token = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker A acquires claim");

    let saga = Saga::<Vec<&'static str>>::new("order_flow")
        .with_store(store_arc)
        .step(
            "step_1",
            |ctx| {
                ctx.push("exec_1");
                async { Ok(()) }
            },
            |_| async { Ok(()) },
        )
        .step(
            "step_2",
            |ctx| {
                ctx.push("exec_2");
                async { Ok(()) }
            },
            |_| async { Ok(()) },
        );

    let contended_err = match saga.resume_recoverable(SAGA_ID, vec!["ctx"]).await {
        Err(err) => err,
        Ok(_) => panic!("worker B must fail while worker A holds the claim"),
    };
    assert_eq!(contended_err.handle.version, 0);
    assert!(matches!(
        contended_err.handle.phase,
        SagaRecoveryPhase::Forward
    ));

    // Once the claim is free, retrying via `resume_from_handle` must reconcile
    // the persisted version=2 record and finish step_2 cleanly.
    store
        .release_execution(SAGA_ID, &worker_a_token)
        .await
        .expect("worker A releases claim");

    let report = saga
        .resume_from_handle(*contended_err.handle)
        .await
        .expect("resume_from_handle must reconcile the version == 0 Forward handle");
    assert!(matches!(report.status, SagaStatus::Success));
    assert_eq!(report.context, vec!["ctx", "exec_2"]);
    assert_eq!(
        report.completed_steps,
        vec!["step_1".to_string(), "step_2".to_string()]
    );
}

/// The saga store is not tenant-aware (no tenant column), so tenant isolation is
/// provided by separate databases/schemas per tenant. Records in one tenant's
/// database must be invisible and unclaimable from another's.
#[tokio::test]
async fn tenant_databases_do_not_share_saga_records() {
    const SAGA_ID: &str = "saga-tenant-shared-id";
    let (_pool_a, store_a) = setup(4).await;
    let (_pool_b, store_b) = setup(4).await;

    store_a
        .save_record_cas(&pending_record(SAGA_ID), 0)
        .await
        .expect("tenant A inserts saga");

    // Tenant B's database cannot see the record.
    assert!(
        store_b
            .load_record(SAGA_ID)
            .await
            .expect("tenant B load")
            .is_none(),
        "tenant B must not observe tenant A's saga record"
    );
    assert!(
        store_b.try_acquire_execution(SAGA_ID).await.is_err(),
        "tenant B must not claim a saga that only exists in tenant A"
    );

    // Tenant A still owns a healthy, claimable record.
    store_a
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("tenant A claims its own saga");
}
