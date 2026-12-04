//! Workflow orchestration using the Saga pattern with reversible compensation.
//!
//! # Recovery boundary
//!
//! Saga recovery is **process-local**. When a step fails, the coordinator returns a
//! [`SagaRecoveryHandle`] that retains the mutated context and execution state so the
//! same process can resume compensation. [`SagaRecord`] persists step state, claim
//! fencing, and errors, but not the runnable context, so a crashed process cannot
//! resume a saga from the database.
//!
//! There is deliberately no background `SagaRecoveryService`: making one durable would
//! require serialized context (plus an encryption story), a registry of saga
//! definitions, and idempotent resume for forward steps and compensations - effectively
//! a second durable engine next to [`crate::Engine`]. The direction is to converge onto
//! the workflow engine instead. Use [`SagaStore`] to inspect or cancel stuck runs, and
//! prefer workflows for anything that must survive a process restart.

pub mod coordinator;
pub mod error;
pub mod step;

#[cfg(feature = "redis")]
pub use coordinator::RedisSagaStore;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use coordinator::SqlSagaStore;
pub use coordinator::{
    InMemorySagaStore, Saga, SagaRecord, SagaRecoveryError, SagaRecoveryHandle, SagaRecoveryPhase,
    SagaReport, SagaStatus, SagaStore, compensation_idempotency_key, forward_idempotency_key,
};
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use coordinator::{SAGA_MIGRATION_ID, saga_migrations};
pub use error::SagaError;
pub use step::{FunctionalStep, SagaFuture, Step};
