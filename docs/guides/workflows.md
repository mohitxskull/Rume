---
title: Workflows
description: Durable, replayable workflows with recorded steps, sleeps, leases, recovery, and a SQL journal.
tags: [workflow, durability, replay, jobs, leases, recovery]
crate: rume-workflow
capability: workflow
version: 0.1
summary: rume-workflow runs ordinary async Rust functions as durable workflows. Steps and sleeps are journaled so each advance replays recorded results instead of repeating side effects, while a SQL store, job-queue worker, and recovery service carry long-running runs across processes.
---

# Workflows

Enable the `workflow` feature; `rume::workflow` re-exports `rume-workflow`.
A workflow is an async function whose side effects are wrapped in recorded
steps. The engine persists each step result and, on the next advance, replays
the function from the top, returning recorded results instead of executing them
again.

## Define a workflow

```rust
use std::time::Duration;
use rume::workflow::{Error, Run, Workflow};

#[derive(serde::Serialize, serde::Deserialize)]
struct Onboard { user_id: u64 }

impl Workflow for Onboard {
    const NAME: &'static str = "users.onboard";
    type Output = String;

    async fn run(self, run: &Run) -> Result<String, Error> {
        let email = run.step("send welcome", async {
            Ok::<_, Error>(format!("welcome-{}@example.com", self.user_id))
        }).await?;
        run.sleep(Duration::from_secs(60)).await?;
        run.step("send tips", async { Ok::<_, Error>(format!("tips-{email}")) }).await
    }
}
```

`Workflow` requires `Serialize + DeserializeOwned + Send + Sync + 'static`.
`NAME` is persisted with the run, so renaming it orphans in-flight runs, and
`Output` must be serializable.

## Run, steps, and replay

`Engine::new(store)` drives a `Store`; `start(&workflow)` persists a run and
returns its `RunId`, `advance::<W>(&id)` executes one advance, and
`start_and_advance` combines them. `Advance` is `Completed(output)`,
`Suspended { wake_at }`, `Busy { leased_until }`, or `AlreadyFinished(status)`.
`InMemoryStore` is for tests and local tooling only and loses state on restart.

`Run::step(name, future)` executes `work` once and records its result under
`name`; on replay the recorded result is returned without polling `work`. Pass a
lazy future (an async block or async fn call), never an already-spawned task.
`Run::sleep` and `Run::sleep_until` suspend until the wake time, so a workflow
can span days without holding a worker; `Run::id` and `Run::now` expose the run
identity and fixed clock.

Keep workflows deterministic: all I/O happens inside steps; branch only on
workflow input and recorded step/sleep results; read time through `Run::now`;
keep step names unique; never nest steps or put a sleep inside a step.

## SQL store

`SqlWorkflowStore::new(Arc::new(backend))` implements `Store` for SQLite,
PostgreSQL, and MySQL; `ensure_schema()` is idempotent and applies
`WORKFLOW_MIGRATION_ID` plus `WORKFLOW_LEASE_MIGRATION_ID` through the Rume
migration ledger. Journal commits run in a transaction with a row lock (or
SQLite's `BEGIN IMMEDIATE`) so two advances cannot lose entries. `Store` also
exposes `list`, `cancel`, `retry`, `prune`, `overdue`, and `claim_due`; run
statuses are `pending`, `running`, `sleeping`, `waiting`, `completed`, `failed`,
and `cancelled`.

## Leases and recovery

An advance claims the run with a lease (`DEFAULT_ADVANCE_LEASE` is 300 seconds)
and a fencing token. A commit is accepted only while the token still matches, so
a reclaimed run rejects the old holder with `StoreError::LeaseLost`. The lease is
not renewed in this engine yet: keep it above the longest expected step, or make
steps idempotent, because execution is at-least-once.

`WorkflowRecovery` is a `RuntimeService` in the `Scheduler` role. Each pass
claims due runs with `Store::claim_due` (which pushes their wake time forward),
then enqueues a zero-delay `AdvanceJob` for each. Defaults are a 60-second claim
lease, 100 runs per pass, and a 30-second interval; `with_lease`, `with_limit`,
and `with_interval` override them. A failed enqueue is counted in
`RecoveryReport` and retried after the lease expires.

## Worker

`AdvanceJob` is a `Job` named `rume.workflow.advance`. `WorkflowRegistry` maps
each `Workflow::NAME` to a type-erased advance handler. `WorkflowWorker`
implements `JobHandler<AdvanceJob>`: it advances the run and, when the run
suspends with a wake time, asks a `WorkflowScheduler` to enqueue the next
advance with the remaining delay; `QueueScheduler` is the `JobQueue`-backed
implementation. Unknown workflow names are fatal; store errors are retryable.

## CLI

```bash
rume workflow list [--status <s>] [--name <wf>] [--limit 50] [--json]
rume workflow show <id> [--json]
rume workflow cancel <id> [--reason <r>]
rume workflow retry <id>
rume workflow prune [--hours 24]
rume workflow recover [--json]
```

The CLI connects to `DATABASE_URL` (or `database.url`), ensures the schema, and
administers runs. Payloads (input, output, step outputs) are never printed; the
human and JSON views expose metadata and byte counts only. `recover` lists
overdue sleeping runs; the runtime recovery service requeues them.

## Related

- [Persistence](persistence.md)
- [Runtime and services](runtime-and-services.md)
- [CLI reference](../reference/cli.md)
