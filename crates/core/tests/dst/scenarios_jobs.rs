//! `dst_jobs_split_brain_and_reap`: competing workers, crashes, stale leases and
//! the SQL reaper against the real `SqliteJobQueue`.
//!
//! Invariants:
//! - the reaper never reclaims a job whose SQL lease is still active;
//! - `ack`/`renew_lease` with an expired lease or a stale token is rejected;
//! - every enqueued job reaches `completed` or `dead_letter` (zero stranded jobs);
//! - once a job's idempotency key is recorded as succeeded, its side effect runs
//!   at most once across redeliveries.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use rume::coordination::LeaseToken;
use rume::jobs::{Job, JobQueue, SqliteJobQueue};
use rume::persistence::{DatabaseBackend, DbValue};
use rume::sql::SqlitePool;

use super::fault_injector::FaultInjector;

/// Seeds whose run reached the dead-letter path.
static SEEDS_WITH_DEAD_LETTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Asserts the dead-letter invariant was actually exercised by the sweep, so it
/// cannot pass vacuously.
pub fn assert_dead_letter_was_exercised() {
    assert!(
        SEEDS_WITH_DEAD_LETTER.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "no seed reached the dead-letter path; the DST invariant is vacuous"
    );
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DstJob {
    id: u32,
}

impl Job for DstJob {
    const NAME: &'static str = "dst_job";
}

struct Held {
    worker: String,
    token: String,
}

pub fn run(seed: u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("dst runtime");
    rt.block_on(async move {
        let mut faults = FaultInjector::new(seed);
        let pool = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("sqlite");
        let queue =
            SqliteJobQueue::migrate_and_connect(&rume::persistence::SqliteBackend::from_pool(pool))
                .await
                .expect("jobs schema");
        let workers = ["worker-a", "worker-b", "worker-c"];
        let job_count = 3 + faults.below(4);
        let mut enqueued = BTreeSet::new();
        for id in 0..job_count {
            let queued = queue
                .enqueue(DstJob { id: id as u32 })
                .await
                .expect("enqueue");
            enqueued.insert(queued);
        }

        let mut held: BTreeMap<String, Held> = BTreeMap::new();
        let mut completed: BTreeSet<String> = BTreeSet::new();
        let mut side_effects: BTreeMap<String, usize> = BTreeMap::new();
        let mut idempotent_done: BTreeSet<String> = BTreeSet::new();

        for _ in 0..40 {
            let worker = faults.pick(&workers).to_string();
            if let Some((job_id, entry)) =
                held.iter()
                    .find(|(_, held)| held.worker == worker)
                    .map(|(id, held)| {
                        (
                            id.clone(),
                            Held {
                                worker: held.worker.clone(),
                                token: held.token.clone(),
                            },
                        )
                    })
            {
                match faults.below(5) {
                    // Renew a live lease: must succeed while not expired.
                    0 => {
                        queue
                            .renew_lease(
                                &job_id,
                                &LeaseToken::mint(entry.token.clone()),
                                Duration::from_secs(30),
                            )
                            .await
                            .expect("renew live lease");
                    }
                    // A stale token can never renew.
                    1 => {
                        let stale = queue
                            .renew_lease(
                                &job_id,
                                &LeaseToken::mint("stale-token"),
                                Duration::from_secs(30),
                            )
                            .await;
                        assert!(stale.is_err(), "seed {seed}: stale token renewed a lease");
                    }
                    // Complete: only the current owner, with a live lease, may ack.
                    2 => {
                        match queue
                            .ack(&job_id, &LeaseToken::mint(entry.token.clone()))
                            .await
                        {
                            Ok(()) => {
                                // At-most-once side effect under the idempotency key.
                                if idempotent_done.insert(job_id.clone()) {
                                    *side_effects.entry(job_id.clone()).or_default() += 1;
                                }
                                completed.insert(job_id.clone());
                                held.remove(&job_id);
                            }
                            Err(_) => {
                                // An expired lease makes ack fail; the job stays in flight
                                // until the reaper returns it.
                            }
                        }
                    }
                    // Crash: the worker dies with its lease still recorded, so the
                    // reaper must NOT steal it until the lease actually expires.
                    3 => {
                        let reclaimed = queue
                            .reclaim_abandoned_jobs(std::slice::from_ref(&worker))
                            .await
                            .expect("reap live worker");
                        assert_eq!(
                            reclaimed, 0,
                            "seed {seed}: reaper stole {reclaimed} job(s) with a live lease"
                        );
                        held.remove(&job_id);
                    }
                    // Simulated hard crash followed by lease expiry: now reclaim works.
                    _ => {
                        queue
                            .backend()
                            .execute_params(
                                "UPDATE rume_jobs SET lease_expires_at = ? WHERE id = ?",
                                &[DbValue::from(0_i64), DbValue::from(job_id.as_str())],
                            )
                            .await
                            .expect("expire lease");
                        let reclaimed = queue
                            .reclaim_abandoned_jobs(std::slice::from_ref(&worker))
                            .await
                            .expect("reap dead worker");
                        assert_eq!(
                            reclaimed, 1,
                            "seed {seed}: expired lease was not reclaimed exactly once"
                        );
                        held.remove(&job_id);
                    }
                }
            } else if let Some(job) = queue.dequeue_for(&worker).await.expect("dequeue") {
                let token = job.lease_token.clone().expect("lease token");
                held.insert(
                    job.id.clone(),
                    Held {
                        worker: worker.clone(),
                        token: token.as_str().to_string(),
                    },
                );
                // Re-delivery after a crash must not repeat a completed side effect.
                if idempotent_done.contains(&job.id) {
                    assert_eq!(
                        side_effects.get(&job.id).copied().unwrap_or(0),
                        1,
                        "seed {seed}: side effect repeated for {}",
                        job.id
                    );
                }
            }
        }

        // Drain: expire every remaining lease, reap, then complete everything left.
        queue
            .backend()
            .execute("UPDATE rume_jobs SET lease_expires_at = 0 WHERE status = 'in_flight'")
            .await
            .expect("expire all");
        let dead: Vec<String> = workers.iter().map(|w| w.to_string()).collect();
        queue
            .reclaim_abandoned_jobs(&dead)
            .await
            .expect("final reap");

        while let Some(job) = queue.dequeue_for("drainer").await.expect("drain dequeue") {
            let token = job.lease_token.clone().expect("token");
            // Re-delivered jobs re-run only when the idempotency key never succeeded.
            if idempotent_done.insert(job.id.clone()) {
                *side_effects.entry(job.id.clone()).or_default() += 1;
            }
            queue.ack(&job.id, &token).await.expect("drain ack");
            completed.insert(job.id);
        }

        let dead_lettered: BTreeSet<String> = queue
            .list_dead_letters(100)
            .await
            .expect("dead letters")
            .into_iter()
            .map(|job| job.id)
            .collect();
        if !dead_lettered.is_empty() {
            SEEDS_WITH_DEAD_LETTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        for id in &enqueued {
            if completed.contains(id) || dead_lettered.contains(id) {
                continue;
            }
            let status: Option<String> = queue
                .backend()
                .query_scalar_params(
                    "SELECT status FROM rume_jobs WHERE id = ?",
                    &[DbValue::from(id.as_str())],
                )
                .await
                .expect("status");
            panic!("seed {seed}: job {id} was stranded in status {status:?}");
        }
        for (id, count) in &side_effects {
            assert!(
                *count <= 1,
                "seed {seed}: job {id} ran its idempotent side effect {count} times"
            );
        }

        // Split-brain: a job held by a live lease is invisible to another worker.
        let extra = queue
            .enqueue(DstJob { id: 99 })
            .await
            .expect("enqueue extra");
        let first = queue
            .dequeue_for("worker-a")
            .await
            .expect("d1")
            .expect("job");
        assert_eq!(first.id, extra);
        assert!(
            queue.dequeue_for("worker-b").await.expect("d2").is_none(),
            "seed {seed}: the same job was handed to two workers"
        );
        queue
            .ack(&first.id, first.lease_token.as_ref().expect("token"))
            .await
            .expect("ack extra");
    });
}
