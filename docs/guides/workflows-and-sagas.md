---
title: Workflows and sagas
description: Durable replayable workflows, leased tenant-scoped runs, recovery, and the distributed Saga coordinator.
tags: [workflow, saga, durability, replay, lease, recovery]
crate: rume-workflow
capability: workflow
version: 0.1
summary: rume-workflow provides durable replayable workflows whose steps are journaled, leased runs with recovery, and a distributed Saga coordinator. A crashed run replays committed steps from the journal and resumes at the first unfinished one. Leases are fenced so a stale worker cannot commit.
---

# Workflows and sagas

A workflow is a serializable value whose `run` method records each step. The
journal makes execution durable and replayable.

```rust
use rume::workflow::{Run, Workflow};

#[derive(serde::Serialize, serde::Deserialize)]
struct Quote { price_cents: u64 }

impl Workflow for Quote {
    const NAME: &'static str = "quote";
    type Output = u64;

    async fn run(self, run: &Run) -> Result<u64, rume::workflow::Error> {
        let subtotal = run.step("subtotal", async { Ok::<_, rume::workflow::Error>(self.price_cents) }).await?;
        let tax = run.step("tax", async { Ok::<_, rume::workflow::Error>(subtotal * 8 / 100) }).await?;
        Ok(subtotal + tax)
    }
}
```

`Engine::start_and_advance` creates a run and drives it. `Advance` reports
`Completed`, `Suspended` (waiting on a sleep or signal), or still running.

## Storage and leases

`SqlWorkflowStore` persists runs for Postgres, MySQL, and SQLite; `InMemoryStore`
is the reference implementation. A worker claims a run with a lease and renews
it with a heartbeat. The lease is fenced by a token: a stale worker's commit is
rejected with `StoreError::LeaseLost` instead of overwriting newer state.

Per-step journal entries live in `rume_workflow_entries`; a run's `entries`
column holds committed entries. Claiming a run merges both in sequence order, so
recovery never re-executes a completed step.

SQL stores evaluate lease expiry and deadlines on the database clock, so clock
skew between callers cannot steal a live lease or strand an expired one.

## Recovery

`recover` reclaims expired runs and resumes them. A crash between a step's
side effect and its journal write is the classic at-least-once boundary: make
step side effects idempotent or key them by run and step.

## Sagas

`Saga` coordinates compensating actions across services. It is backed by SQL,
Redis, or memory, and each step has a forward and a compensation action. A
failed step runs compensations in reverse order.

## Failure modes

- A lease lost mid-advance cancels the in-flight step and discards the commit.
- Non-deterministic steps must not depend on replay-varying inputs.
- A terminal run cannot be claimed again.
- Cancellation revokes the lease so an in-flight advance cannot resurrect it.

## Scope boundaries

Rume supplies the engine and storage; scheduling workers and exposing run
status are application choices. See [Outbox and jobs](outbox-and-jobs.md) and
the [CLI workflow commands](../reference/cli.md).
