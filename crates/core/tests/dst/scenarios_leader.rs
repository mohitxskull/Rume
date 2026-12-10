//! `dst_leader_election_fencing_monotonicity`: four candidates with skewed
//! node clocks, delayed release/resign messages and recycled candidate ids
//! contending for one role on the in-memory elector.
//!
//! Invariants:
//! - every accepted acquire observes a term strictly greater than any term
//!   issued before it (fencing tokens are never reused);
//! - an accepted renew only ever reports the current term;
//! - a resign carrying a stale term is rejected and never evicts the current
//!   leader, even when the candidate id was recycled.

use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use rume::TestClock;
use rume::coordination::{InMemoryLeaderElector, LeaderElector, LeaderLease};

use super::fault_injector::FaultInjector;

const NODES: usize = 4;
const ROUNDS: usize = 60;
const TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
enum Op {
    Acquire,
    Renew(u64),
    Resign(u64),
    Observe,
}

struct Harness {
    elector: InMemoryLeaderElector,
    clocks: Vec<Arc<TestClock>>,
    held: Vec<Option<LeaderLease>>,
    /// Highest term ever issued, across all nodes.
    max_term: u64,
    seed: u64,
}

impl Harness {
    fn candidate(node: usize) -> String {
        // Why recycled: two identities shared by four nodes, so a stale message
        // from an old term can carry the same candidate id as the current leader.
        format!("candidate-{}", node % 2)
    }

    async fn run_op(&mut self, node: usize, op: Op) {
        let candidate = Self::candidate(node);
        let clock = Arc::clone(&self.clocks[node]);
        let seed = self.seed;
        // Each node's operations read that node's clock, exactly like a skewed
        // process would; the elector compares deadlines against the caller's.
        rume_foundation::time::scope(clock, async {
            match op {
                Op::Acquire => {
                    if let Some(lease) = self
                        .elector
                        .try_acquire("dst-leader", &candidate, TTL)
                        .await
                        .expect("acquire")
                    {
                        assert!(
                            lease.term > self.max_term,
                            "seed {seed}: acquired term {} is not greater than the \
                             previously issued term {}",
                            lease.term,
                            self.max_term
                        );
                        self.max_term = lease.term;
                        self.held[node] = Some(lease);
                    }
                }
                Op::Renew(term) => {
                    if let Some(lease) = self
                        .elector
                        .renew("dst-leader", &candidate, term, TTL)
                        .await
                        .expect("renew")
                    {
                        assert_eq!(
                            lease.term, self.max_term,
                            "seed {seed}: renew accepted term {} while {} is current",
                            lease.term, self.max_term
                        );
                    }
                }
                Op::Resign(term) => {
                    if term == 0 {
                        return;
                    }
                    let before = self.elector.get_leader("dst-leader").await.expect("leader");
                    let resigned = self
                        .elector
                        .resign("dst-leader", &candidate, term)
                        .await
                        .expect("resign");
                    if resigned {
                        assert!(
                            before.as_ref().is_some_and(|lease| lease.term == term),
                            "seed {seed}: resign of term {term} succeeded without holding it"
                        );
                        self.held[node] = None;
                    } else if let Some(current) = before {
                        // Stale resign: the leader must be untouched.
                        assert!(
                            current.term >= term,
                            "seed {seed}: rejected resign for term {term} while leader \
                             term {} is lower",
                            current.term
                        );
                        let after = self.elector.get_leader("dst-leader").await.expect("leader");
                        assert_eq!(
                            after.map(|lease| lease.term),
                            Some(current.term),
                            "seed {seed}: stale resign evicted the current leader"
                        );
                    }
                }
                Op::Observe => {
                    let leader = self.elector.get_leader("dst-leader").await.expect("leader");
                    if let Some(lease) = leader {
                        assert!(
                            lease.term <= self.max_term,
                            "seed {seed}: observed term {} above the highest issued {}",
                            lease.term,
                            self.max_term
                        );
                    }
                }
            }
        })
        .await;
    }
}

pub fn run(seed: u64) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("dst runtime");
    rt.block_on(async move {
        let mut faults = FaultInjector::new(seed);
        let base = DateTime::from_timestamp(0, 0).expect("epoch");
        let clocks = (0..NODES)
            .map(|_| {
                let skew = faults.clock_skew_ms();
                Arc::new(TestClock::frozen_at(
                    base + chrono::Duration::milliseconds(skew),
                ))
            })
            .collect();
        let mut harness = Harness {
            elector: InMemoryLeaderElector::new(),
            clocks,
            held: vec![None; NODES],
            max_term: 0,
            seed,
        };
        let mut delayed: Vec<(usize, Op)> = Vec::new();

        for _ in 0..ROUNDS {
            let node = faults.below(NODES);
            let op = match faults.below(4) {
                0 => Op::Acquire,
                1 => Op::Renew(harness.held[node].as_ref().map_or(0, |lease| lease.term)),
                2 => Op::Resign(harness.held[node].as_ref().map_or(0, |lease| lease.term)),
                _ => Op::Observe,
            };
            if faults.percent(30) {
                // Delayed message: it executes later with its captured term.
                delayed.push((node, op));
            } else {
                harness.run_op(node, op).await;
            }

            if !delayed.is_empty() && faults.percent(40) {
                let idx = faults.below(delayed.len());
                let (node, op) = delayed.remove(idx);
                harness.run_op(node, op).await;
            }

            if faults.percent(25) {
                let node = faults.below(NODES);
                harness.clocks[node].advance(Duration::from_secs(faults.below(8) as u64));
            }
        }

        // Drain delayed messages in seeded order.
        faults.shuffle(&mut delayed);
        for (node, op) in delayed {
            harness.run_op(node, op).await;
        }

        // Final consistency: the shared store never regresses a term, and a
        // stale holder can never renew once a newer term exists (fencing).
        for node in 0..NODES {
            let clock = Arc::clone(&harness.clocks[node]);
            let held = harness.held[node].clone();
            let candidate = Harness::candidate(node);
            let max_term = harness.max_term;
            let leader = harness
                .elector
                .get_leader("dst-leader")
                .await
                .expect("leader");
            assert!(
                leader.as_ref().is_none_or(|lease| lease.term == max_term),
                "seed {seed}: leader term regressed below the highest issued {max_term}"
            );
            rume_foundation::time::scope(clock, async {
                let Some(lease) = held else {
                    return;
                };
                if let Some(renewed) = harness
                    .elector
                    .renew("dst-leader", &candidate, lease.term, TTL)
                    .await
                    .expect("renew")
                {
                    assert_eq!(
                        renewed.term, max_term,
                        "seed {seed}: node {node} renewed stale term {} after term \
                         {max_term} was issued",
                        lease.term
                    );
                }
            })
            .await;
        }
    });
}
