//! Live Saga CAS/fencing conformance across PostgreSQL, MySQL, and Redis.
//!
//! These mirror the SQLite unit tests in
//! `crates/workflow/src/saga/coordinator/sql_store.rs` against real backends:
//! atomic claim acquisition, stale claim-token fencing, lease expiry takeover,
//! incomplete-saga recovery, forward-handle reconciliation, and compensation
//! retry.
//!
//! Tenant scoping: the saga schema has no tenant column (`saga_id` is the
//! primary key), so the store itself is not tenant-aware. Tenant isolation is a
//! deployment concern (one database/schema or Redis namespace per tenant),
//! which the tenant test exercises at that boundary.

#![cfg(all(
    feature = "workflow",
    any(feature = "postgres", feature = "mysql", feature = "redis")
))]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rume::persistence::migration::Migrator;
use rume::persistence::{DatabaseBackend, DbValue, SqlDialect};
use rume::saga::{
    Saga, SagaRecord, SagaRecoveryPhase, SagaStatus, SagaStore, SqlSagaStore, saga_migrations,
};

#[cfg(feature = "mysql")]
use rume::persistence::mysql::MysqlBackend;
#[cfg(feature = "postgres")]
use rume::persistence::pool::DatabasePool;
#[cfg(feature = "postgres")]
use rume::persistence::postgres::PostgresBackend;
#[cfg(feature = "redis")]
use rume::redis::{RedisNamespace, RedisPool};
#[cfg(feature = "redis")]
use rume::saga::RedisSagaStore;

use crate::common;

#[derive(Debug, Clone, Copy)]
enum BackendKind {
    #[cfg(feature = "postgres")]
    Postgres,
    #[cfg(feature = "mysql")]
    MySql,
    #[cfg(feature = "redis")]
    Redis,
}

/// One isolated backing store plus the saga store under test.
enum Backend {
    #[cfg(feature = "postgres")]
    Postgres(DatabasePool<PostgresBackend>),
    #[cfg(feature = "mysql")]
    MySql(DatabasePool<MysqlBackend>),
    #[cfg(feature = "redis")]
    Redis { pool: RedisPool, prefix: String },
}

struct Fixture {
    backend: Backend,
    store: Arc<dyn SagaStore>,
}

impl Fixture {
    async fn new(kind: BackendKind, max_connections: u32) -> Self {
        let backend = match kind {
            #[cfg(feature = "postgres")]
            BackendKind::Postgres => {
                let (_db_name, pool) =
                    common::containers::create_isolated_postgres_pool(max_connections).await;
                Migrator::new()
                    .add_migrations(saga_migrations(SqlDialect::Postgres))
                    .run_pending_backend(pool.backend())
                    .await
                    .expect("apply postgres saga migrations");
                Backend::Postgres(pool)
            }
            #[cfg(feature = "mysql")]
            BackendKind::MySql => {
                let (_db_name, mut config) = common::containers::create_isolated_mysql_db().await;
                config.max_connections = max_connections;
                config.min_connections = 1;
                let backend = MysqlBackend::new(&config).expect("create mysql saga backend");
                Migrator::new()
                    .add_migrations(saga_migrations(SqlDialect::MySql))
                    .run_pending_backend(&backend)
                    .await
                    .expect("apply mysql saga migrations");
                let pool = rume::persistence::pool::DatabasePool::new(backend, config);
                Backend::MySql(pool)
            }
            #[cfg(feature = "redis")]
            BackendKind::Redis => {
                let url = common::containers::redis_base_url().await;
                let pool = RedisPool::from_url(&url).expect("create redis pool");
                // Why a unique prefix: one shared Redis server, isolated keyspaces.
                let prefix = format!("rume:test:saga:{}", uuid::Uuid::new_v4().simple());
                Backend::Redis { pool, prefix }
            }
        };
        let store = backend.store();
        Self { backend, store }
    }

    /// A second store instance over the same backing store.
    fn second_store(&self) -> Arc<dyn SagaStore> {
        self.backend.store()
    }

    /// Expires the execution claim so another worker can take it over.
    async fn expire_claim(&self, saga_id: &str) {
        match &self.backend {
            #[cfg(feature = "postgres")]
            Backend::Postgres(pool) => {
                pool.backend()
                    .execute_params(
                        "UPDATE rume_sagas SET claim_expires_at = 0 WHERE saga_id = $1",
                        &[DbValue::Text(saga_id.to_string())],
                    )
                    .await
                    .expect("expire postgres claim lease");
            }
            #[cfg(feature = "mysql")]
            Backend::MySql(pool) => {
                pool.backend()
                    .execute_params(
                        "UPDATE rume_sagas SET claim_expires_at = 0 WHERE saga_id = ?",
                        &[DbValue::Text(saga_id.to_string())],
                    )
                    .await
                    .expect("expire mysql claim lease");
            }
            #[cfg(feature = "redis")]
            Backend::Redis { pool, prefix } => {
                let namespace = RedisNamespace::new(prefix.clone()).expect("saga namespace");
                let key = namespace.member(&format!("claim:{saga_id}"));
                let mut conn = pool.get().await.expect("redis connection");
                let _: i64 = redis::cmd("DEL")
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .expect("delete redis claim key");
            }
        }
    }
}

impl Backend {
    fn store(&self) -> Arc<dyn SagaStore> {
        match self {
            #[cfg(feature = "postgres")]
            Backend::Postgres(pool) => {
                Arc::new(SqlSagaStore::from_database_backend(pool.backend().clone()))
            }
            #[cfg(feature = "mysql")]
            Backend::MySql(pool) => {
                Arc::new(SqlSagaStore::from_database_backend(pool.backend().clone()))
            }
            #[cfg(feature = "redis")]
            Backend::Redis { pool, prefix } => Arc::new(
                RedisSagaStore::new(pool.clone())
                    .try_with_prefix(prefix.clone())
                    .expect("configure redis saga namespace"),
            ),
        }
    }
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

async fn run_all(kind: BackendKind) {
    concurrent_claims_have_exactly_one_winner_and_fence_the_loser(kind).await;
    superseded_claim_token_is_rejected_for_renew_and_cas(kind).await;
    expired_claim_lease_allows_takeover_and_fences_original_token(kind).await;
    incomplete_saga_recovery_lists_and_loads_authoritative_record(kind).await;
    forward_recovery_reconciles_stale_version_zero_handle(kind).await;
    tenant_databases_do_not_share_saga_records(kind).await;
    retry_compensation_resumes_a_trapped_compensation_failure(kind).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_saga_cas_fencing_and_recovery_conformance() {
    run_all(BackendKind::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_saga_cas_fencing_and_recovery_conformance() {
    run_all(BackendKind::MySql).await;
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_saga_cas_fencing_and_recovery_conformance() {
    run_all(BackendKind::Redis).await;
}

/// Two concurrent claims on the same saga: exactly one wins, and any foreign
/// (stale) claim token is rejected for renew and CAS.
async fn concurrent_claims_have_exactly_one_winner_and_fence_the_loser(kind: BackendKind) {
    const SAGA_ID: &str = "saga-concurrent-claim";
    let fixture = Fixture::new(kind, 8).await;
    let store = Arc::clone(&fixture.store);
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

    assert!(
        store
            .renew_execution(SAGA_ID, &winner_token)
            .await
            .expect("winner renew"),
        "winning claimant must be able to renew its lease"
    );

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
async fn superseded_claim_token_is_rejected_for_renew_and_cas(kind: BackendKind) {
    const SAGA_ID: &str = "saga-superseded-token";
    let fixture = Fixture::new(kind, 4).await;
    let store = Arc::clone(&fixture.store);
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
async fn expired_claim_lease_allows_takeover_and_fences_original_token(kind: BackendKind) {
    const SAGA_ID: &str = "saga-lease-expiry";
    let fixture = Fixture::new(kind, 4).await;
    let store = Arc::clone(&fixture.store);
    let rec = pending_record(SAGA_ID);
    store.save_record_cas(&rec, 0).await.expect("insert");

    let token_a = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker A acquires claim");

    // Why expire the stored claim instead of sleeping past a short TTL: the
    // acquire/renew SQL compares against the database clock, and Redis expires
    // the claim key; both are observed exactly by clearing the claim.
    fixture.expire_claim(SAGA_ID).await;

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
async fn incomplete_saga_recovery_lists_and_loads_authoritative_record(kind: BackendKind) {
    const SAGA_ID: &str = "saga-incomplete";
    let fixture = Fixture::new(kind, 4).await;
    let store = Arc::clone(&fixture.store);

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

    assert!(store.save_record_cas(&rec1, 0).await.is_err());

    let mut rec2 = rec1.clone();
    rec2.completed_steps.push("reserve".into());
    rec2.version = 2;
    assert!(store.save_record_cas(&rec2, 99).await.is_err());

    store
        .save_record_cas(&rec2, 1)
        .await
        .expect("cas update with expected_version=1");

    let store2 = fixture.second_store();
    let loaded = store2
        .load_record(SAGA_ID)
        .await
        .expect("load_record")
        .expect("record should exist");
    assert_eq!(loaded.version, 2);
    assert_eq!(loaded.completed_steps, vec!["reserve".to_string()]);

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
/// authoritative record instead of failing CAS forever.
async fn forward_recovery_reconciles_stale_version_zero_handle(kind: BackendKind) {
    const SAGA_ID: &str = "saga-v0-forward";
    let fixture = Fixture::new(kind, 8).await;
    let store = Arc::clone(&fixture.store);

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

    let worker_a_token = store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("worker A acquires claim");

    let saga = Saga::<Vec<&'static str>>::new("order_flow")
        .with_store(Arc::clone(&store))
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

/// Tenant isolation is provided by separate databases/schemas (SQL) or
/// namespaces (Redis); records in one tenant's store must be invisible and
/// unclaimable from another's.
async fn tenant_databases_do_not_share_saga_records(kind: BackendKind) {
    const SAGA_ID: &str = "saga-tenant-shared-id";
    let tenant_a = Fixture::new(kind, 4).await;
    let tenant_b = Fixture::new(kind, 4).await;

    tenant_a
        .store
        .save_record_cas(&pending_record(SAGA_ID), 0)
        .await
        .expect("tenant A inserts saga");

    assert!(
        tenant_b
            .store
            .load_record(SAGA_ID)
            .await
            .expect("tenant B load")
            .is_none(),
        "tenant B must not observe tenant A's saga record"
    );
    assert!(
        tenant_b.store.try_acquire_execution(SAGA_ID).await.is_err(),
        "tenant B must not claim a saga that only exists in tenant A"
    );

    tenant_a
        .store
        .try_acquire_execution(SAGA_ID)
        .await
        .expect("tenant A claims its own saga");
}

/// A trapped compensation failure is persisted and can be resumed by
/// `retry_compensation` on any backend.
async fn retry_compensation_resumes_a_trapped_compensation_failure(kind: BackendKind) {
    let fixture = Fixture::new(kind, 4).await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_c = Arc::clone(&attempts);

    let saga = Saga::<()>::new("retry_comp")
        .with_store(Arc::clone(&fixture.store))
        .step(
            "reserve",
            |_| async { Ok(()) },
            move |_| {
                let attempts = Arc::clone(&attempts_c);
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        Err(rume::saga::SagaError::Aborted {
                            saga: "retry_comp".into(),
                            reason: "compensation failed once".into(),
                        })
                    } else {
                        Ok(())
                    }
                }
            },
        )
        .step(
            "charge",
            |_| async {
                Err(rume::saga::SagaError::Aborted {
                    saga: "retry_comp".into(),
                    reason: "forward failed".into(),
                })
            },
            |_| async { Ok(()) },
        );

    let saga_id = format!("s-retry-{}", uuid::Uuid::new_v4().simple());
    let report = saga.run_with_id(&saga_id, ()).await.expect("run");
    assert!(
        matches!(report.status, SagaStatus::CompensationFailed { .. }),
        "expected a trapped compensation failure, got {:?}",
        report.status
    );

    let report = saga
        .retry_compensation(&saga_id, (), std::time::Duration::ZERO)
        .await
        .expect("retry compensation");
    assert!(
        matches!(report.status, SagaStatus::Compensated { .. }),
        "expected compensation to succeed on retry, got {:?}",
        report.status
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}
