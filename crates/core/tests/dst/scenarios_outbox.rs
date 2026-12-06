//! `dst_outbox_relay_duplication_and_lease_loss`: competing relays, crashes and
//! lease expiry against the real `SqlOutboxRepository` on SQLite.
//!
//! Invariants:
//! - a dispatch that hangs past its lease is fenced: the old lease token can
//!   never mark the row published after recovery;
//! - every committed outbox row is delivered at least once (at-least-once);
//! - no row is stuck `in_flight` after recovery.

use std::collections::BTreeMap;

use rume::outbox::{OutboxMessage, OutboxRepository, SqlOutboxRepository};
use rume::persistence::{DatabaseBackend, DbValue, SqliteBackend};

use super::fault_injector::FaultInjector;

const LEASE_MS: u64 = 30_000;

pub fn run(seed: u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("dst runtime");
    rt.block_on(async move {
        let mut faults = FaultInjector::new(seed);
        let backend = SqliteBackend::in_memory().await.expect("sqlite");
        backend.init_outbox_table().await.expect("outbox schema");
        let repo = SqlOutboxRepository::new(backend.clone());

        let message_count = 3 + faults.below(4);
        for id in 0..message_count {
            repo.save(OutboxMessage::new(
                format!("dst-msg-{id}"),
                "dst.event",
                vec![id as u8],
            ))
            .await
            .expect("save outbox message");
        }

        // At-least-once delivery ledger and the tokens held by "hanging" relays.
        let mut delivered: BTreeMap<String, usize> = BTreeMap::new();
        let mut hanging: Vec<(String, String)> = Vec::new();

        for _ in 0..30 {
            match faults.below(4) {
                // A relay claims a batch and processes (or crashes on) each message.
                0 | 1 => {
                    let limit = 1 + faults.below(3);
                    let claimed = repo
                        .claim_pending_with_lease(limit, LEASE_MS)
                        .await
                        .expect("claim");
                    for msg in claimed {
                        let token = msg.lease_token.clone().expect("lease token");
                        match faults.below(4) {
                            0 => {
                                repo.mark_published(&msg.id, &token).await.expect("publish");
                                *delivered.entry(msg.id.clone()).or_default() += 1;
                            }
                            1 => {
                                repo.renew_outbox_lease(&msg.id, &token, LEASE_MS)
                                    .await
                                    .expect("renew live lease");
                                hanging.push((msg.id.clone(), token));
                            }
                            2 => {
                                // Worker died while dispatching: the row stays
                                // in flight until its lease expires.
                                hanging.push((msg.id, token));
                            }
                            _ => {
                                // A stale token (another relay owns the lease)
                                // must never publish.
                                assert!(
                                    repo.mark_published(&msg.id, "stale-token").await.is_err(),
                                    "seed {seed}: stale token published {}",
                                    msg.id
                                );
                                // The real owner still holds the lease; release it later.
                                hanging.push((msg.id, token));
                            }
                        }
                    }
                }
                // Expire one hanging lease and recover it: the old token is now fenced.
                _ => {
                    if let Some((id, token)) = hanging.pop() {
                        expire_lease(&backend, &id).await;
                        repo.recover_expired_claims_with_max_retries(0, 100)
                            .await
                            .expect("recover");
                        assert!(
                            repo.mark_published(&id, &token).await.is_err(),
                            "seed {seed}: a recovered lease still published {id}"
                        );
                    }
                }
            }
        }

        // Recover every remaining hanging lease, then drain all pending rows.
        for (id, token) in hanging.drain(..) {
            expire_lease(&backend, &id).await;
            repo.recover_expired_claims_with_max_retries(0, 100)
                .await
                .expect("recover");
            assert!(
                repo.mark_published(&id, &token).await.is_err(),
                "seed {seed}: a recovered lease still published {id}"
            );
        }
        loop {
            let claimed = repo
                .claim_pending_with_lease(10, LEASE_MS)
                .await
                .expect("drain claim");
            if claimed.is_empty() {
                break;
            }
            for msg in claimed {
                let token = msg.lease_token.clone().expect("token");
                repo.mark_published(&msg.id, &token)
                    .await
                    .expect("drain publish");
                *delivered.entry(msg.id.clone()).or_default() += 1;
            }
        }

        for id in 0..message_count {
            let id = format!("dst-msg-{id}");
            assert!(
                delivered.get(&id).copied().unwrap_or(0) >= 1,
                "seed {seed}: outbox row {id} was never delivered"
            );
        }
        let in_flight: Option<String> = backend
            .query_scalar_params(
                "SELECT COUNT(*) FROM rume_outbox WHERE status = 'inflight'",
                &[],
            )
            .await
            .expect("count in flight");
        assert_eq!(
            in_flight.as_deref(),
            Some("0"),
            "seed {seed}: rows stuck in flight after recovery"
        );
    });
}

async fn expire_lease(backend: &SqliteBackend, id: &str) {
    backend
        .execute_params(
            "UPDATE rume_outbox SET lease_expires_at = 0 WHERE id = ?",
            &[DbValue::from(id)],
        )
        .await
        .expect("expire lease");
}
