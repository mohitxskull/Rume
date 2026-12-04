//! Job batch orchestration (`JobBatch`, `BatchStore`, `InMemoryBatchStore`, `SqlBatchStore`).

mod builder;
mod callbacks;
mod memory;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
mod sql;
mod store;
mod types;

#[cfg(test)]
mod tests;

pub use builder::BatchBuilder;
pub use memory::InMemoryBatchStore;
#[cfg(any(feature = "sqlite", feature = "postgres", feature = "mysql"))]
pub use sql::{BATCHES_MIGRATION_ID, SqlBatchStore, migrations};
pub use store::BatchStore;
pub use types::{BatchId, BatchStatus, JobBatch};
