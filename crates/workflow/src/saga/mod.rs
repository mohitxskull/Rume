//! Workflow orchestration using the Saga pattern with reversible compensation.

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
