//! `dst_saga_crash_and_compensation`: seeded forward/compensation failures,
//! stale claim tokens and `retry_compensation` against the real in-memory store.
//!
//! Invariants:
//! - a save with a stale claim token is rejected (zero stale-claim overwrites);
//! - every execution ends in a consistent terminal state: `Success` has no
//!   compensated steps, `Compensated` has compensated every completed step;
//! - a `CompensationFailed` record can always be driven to a terminal state by
//!   `retry_compensation` once compensation stops failing.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rume::saga::*;

use super::fault_injector::FaultInjector;

fn aborted(reason: &str) -> SagaError {
    SagaError::Aborted {
        saga: "dst_saga".into(),
        reason: reason.into(),
    }
}

pub fn run(seed: u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("dst runtime");
    rt.block_on(async move {
        let mut faults = FaultInjector::new(seed);
        let store = Arc::new(InMemorySagaStore::new());

        let steps = 2 + faults.below(3);
        let failing_step = (faults.percent(60)).then(|| faults.below(steps));
        let compensation_failures = if faults.percent(50) {
            1 + faults.below(2)
        } else {
            0
        };
        let compensation_attempts = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::clone(&compensation_attempts);
        let saga_id = format!("dst-saga-{seed}");

        let mut saga = Saga::<()>::new("dst_saga").with_store(store.clone());
        for step in 0..steps {
            let fail_forward = failing_step == Some(step);
            let attempts = Arc::clone(&attempts);
            saga = saga.step(
                format!("step-{step}"),
                move |_| async move {
                    if fail_forward {
                        Err(aborted("forward failed"))
                    } else {
                        Ok(())
                    }
                },
                move |_| {
                    let attempts = Arc::clone(&attempts);
                    async move {
                        if attempts.fetch_add(1, Ordering::SeqCst) < compensation_failures {
                            Err(aborted("compensation failed"))
                        } else {
                            Ok(())
                        }
                    }
                },
            );
        }

        let report = saga.run_with_id(&saga_id, ()).await.expect("saga run");
        assert_consistent(
            &report.status,
            &report.completed_steps,
            &report.compensated_steps,
        );

        // A stale claim token must never overwrite the record.
        let stale = store
            .try_acquire_execution(&saga_id)
            .await
            .expect("acquire claim");
        let record = store
            .load_record(&saga_id)
            .await
            .expect("load")
            .expect("record");
        let mut forged = record.clone();
        forged.version = record.version + 1;
        let stale_save = store
            .save_record_cas_with_claim(&forged, record.version, Some("stale-token"))
            .await;
        assert!(
            stale_save.is_err(),
            "seed {seed}: a stale claim token overwrote the saga record"
        );
        store
            .release_execution(&saga_id, &stale)
            .await
            .expect("release claim");

        let mut status = report.status;
        let mut completed = report.completed_steps;
        let mut compensated = report.compensated_steps;
        // Retrying is bounded per caller; compensation eventually stops failing.
        let mut retries = 0;
        while matches!(status, SagaStatus::CompensationFailed { .. }) {
            assert!(
                retries < compensation_failures + 3,
                "seed {seed}: retry never escaped CompensationFailed"
            );
            let retried = saga
                .retry_compensation(&saga_id, (), Duration::ZERO)
                .await
                .expect("retry compensation");
            status = retried.status;
            completed = retried.completed_steps;
            compensated = retried.compensated_steps;
            retries += 1;
        }
        assert!(
            matches!(status, SagaStatus::Compensated { .. } | SagaStatus::Success),
            "seed {seed}: retry ended in non-terminal state {status:?}"
        );
        assert_consistent(&status, &completed, &compensated);
    });
}

fn assert_consistent(status: &SagaStatus, completed: &[String], compensated: &[String]) {
    match status {
        SagaStatus::Success => assert!(
            compensated.is_empty(),
            "Success must not report compensated steps: {compensated:?}"
        ),
        SagaStatus::Compensated { .. } => assert!(
            completed.iter().all(|step| compensated.contains(step)),
            "Compensated must compensate every completed step: {completed:?} vs {compensated:?}"
        ),
        SagaStatus::CompensationFailed {
            compensation_errors,
            ..
        } => assert!(
            !compensation_errors.is_empty(),
            "CompensationFailed requires at least one compensation error"
        ),
        _ => {}
    }
}
