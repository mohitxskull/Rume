//! Cross-dialect conformance for the durable job batch store.
//!
//! Runs the same lifecycle against any live [`DatabaseBackend`] so Postgres and
//! MySQL are exercised in CI instead of only SQLite.

use rume::jobs::{BatchId, BatchStatus, BatchStore, JobBatch, SqlBatchStore};
use rume::persistence::DatabaseBackend;

fn batch(id: &str) -> JobBatch {
    JobBatch {
        id: BatchId(id.to_string()),
        name: "conf".to_string(),
        total_jobs: 2,
        pending_jobs: 2,
        completed_jobs: 0,
        failed_jobs: 0,
        status: BatchStatus::Running,
        then_job_name: Some("then".to_string()),
        then_job_payload: None,
        finally_job_name: Some("finally".to_string()),
        finally_job_payload: None,
        then_dispatched: false,
        finally_dispatched: false,
    }
}

/// Exercises create/load, idempotent outcomes, callback claims, and cancel.
pub async fn sql_batch_store_round_trip<B: DatabaseBackend>(backend: B) {
    let store = SqlBatchStore::from_migrated(backend)
        .await
        .expect("apply job batch schema");

    let id = BatchId("conf-batch".to_string());
    store
        .create_batch(batch("conf-batch"))
        .await
        .expect("create batch");

    let loaded = store
        .load_batch(&id)
        .await
        .expect("load batch")
        .expect("batch exists");
    assert_eq!(loaded.pending_jobs, 2);
    assert_eq!(loaded.then_job_name.as_deref(), Some("then"));

    // Callback claims are exclusive and releasable while the batch runs.
    assert!(store.try_claim_then(&id).await.expect("claim then"));
    assert!(!store.try_claim_then(&id).await.expect("re-claim then"));
    store.release_then_claim(&id).await.expect("release then");
    assert!(store.try_claim_then(&id).await.expect("claim then again"));
    assert!(store.try_claim_finally(&id).await.expect("claim finally"));
    store
        .release_finally_claim(&id)
        .await
        .expect("release finally");

    let after_success = store
        .record_job_success(&id, "job-1")
        .await
        .expect("record success");
    assert_eq!(after_success.pending_jobs, 1);
    assert_eq!(after_success.completed_jobs, 1);

    // A redelivered job must not decrement the counter twice.
    let redelivered = store
        .record_job_success(&id, "job-1")
        .await
        .expect("record duplicate success");
    assert_eq!(redelivered.pending_jobs, 1);
    assert_eq!(redelivered.completed_jobs, 1);

    let after_failure = store
        .record_job_failure(&id, "job-2")
        .await
        .expect("record failure");
    assert_eq!(after_failure.pending_jobs, 0);
    assert_eq!(after_failure.failed_jobs, 1);
    assert_eq!(after_failure.status, BatchStatus::Failed);

    // Cancel is a no-op on a terminal batch.
    store.cancel(&id).await.expect("cancel terminal batch");
    assert_eq!(
        store
            .load_batch(&id)
            .await
            .expect("load terminal")
            .expect("batch exists")
            .status,
        BatchStatus::Failed,
        "cancel must not resurrect a finished batch"
    );

    // All-success reaches the completed terminal state.
    let completed_id = BatchId("conf-completed".to_string());
    store
        .create_batch(batch("conf-completed"))
        .await
        .expect("create completed batch");
    store
        .record_job_success(&completed_id, "job-1")
        .await
        .expect("first success");
    let completed = store
        .record_job_success(&completed_id, "job-2")
        .await
        .expect("second success");
    assert_eq!(completed.status, BatchStatus::Completed);
    assert_eq!(completed.pending_jobs, 0);

    // Cancel only transitions a running batch.
    let cancel_id = BatchId("conf-cancel".to_string());
    store
        .create_batch(batch("conf-cancel"))
        .await
        .expect("create cancellable batch");
    store.cancel(&cancel_id).await.expect("cancel batch");
    assert_eq!(
        store
            .load_batch(&cancel_id)
            .await
            .expect("load cancelled")
            .expect("batch exists")
            .status,
        BatchStatus::Cancelled
    );
}
