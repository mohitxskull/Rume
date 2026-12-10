---
title: Outbox and jobs
description: The transactional outbox relay, durable job queue and worker, retries, batches, and cron scheduling.
tags: [outbox, jobs, worker, queue, cron, messaging, reliability]
crate: rume-messaging
capability: messaging
version: 0.1
summary: rume-messaging ships a transactional outbox, a durable job queue with a supervised worker, retries and dead-lettering, batch callbacks, and a cron scheduler. Dispatch is leased and heartbeat-renewed so a lost lease cancels in-flight work. Handlers are registered explicitly in a JobRegistry.
---

# Outbox and jobs

Two mechanisms move work off the request path:

- **Outbox** writes a message in the same transaction as the business row,
  then a relay dispatches it afterwards.
- **Jobs** are durable units of work consumed by a supervised worker.

## Transactional outbox

```rust
use rume::outbox::{OutboxMessage, OutboxRelay};

let relay = OutboxRelay::new(pool.clone(), move |message: &OutboxMessage| {
    let message = message.clone();
    async move {
        // Dispatch (publish an event, enqueue a job, ...).
        dispatch(message).await
    }
});
```

Write messages with `TransactionalOutbox` inside the same transaction as the
state change, so a crash can never lose the message or double-apply the write.
The relay claims rows with a lease, renews it with a heartbeat, and marks
messages dispatched or failed. If the lease is lost, the in-flight dispatch is
cancelled and the row becomes reclaimable.

`OutboxRelayService` adapts the relay to a `RuntimeService`, so it drains with
the rest of the application on shutdown.

## Jobs

```rust
use rume::jobs::{Job, JobHandler, JobRegistry, JobWorker};

let mut registry = JobRegistry::new();
registry.register(SendEmailHandler);

let worker = JobWorker::new(queue.clone(), std::sync::Arc::new(registry));
```

A job is a serializable value implementing `Job` with a stable `NAME`; its
handler implements `JobHandler<J>`. Queues are backend-specific
(`PostgresJobQueue`, `MysqlJobQueue`, `SqliteJobQueue`). Workers claim rows with
`SKIP LOCKED`, renew a heartbeat, and retry with `RetryPolicy` before moving a job
to the dead-letter queue.

`JobBatch` and `BatchStore` group jobs and run completion callbacks. Idempotency
stores let a handler run at most once per key across retries.

## Cron

`CronScheduler` evaluates cron expressions against a `Clock` and enqueues jobs.
It runs as a supervised service, never as fire-and-forget tasks.

## Failure modes

- Dispatch or handler panics are caught and recorded as failures.
- A lost lease cancels in-flight work instead of letting two workers commit.
- Retry exhaustion moves the job to the DLQ, not an infinite loop.
- Unregistered job names are rejected by the worker.

## Scope boundaries

The outbox delivers at-least-once: make handlers idempotent. Brokers (NATS,
RabbitMQ) are optional transports behind features. See
[Runtime and services](runtime-and-services.md) and [Workflows](workflows.md).
