//! Background outbox processor and message relay.

mod config;
mod dispatcher;
mod engine;
mod handle;
mod health;
mod result;
mod status;

#[cfg(test)]
mod tests;

pub use config::{OutboxRelayConfig, OutboxSweeperConfig};
pub use dispatcher::{CancellableMessageDispatcher, broker_dispatcher};
pub use engine::{DrainOutcome, OutboxRelay};
pub use handle::OutboxRelayHandle;
pub use health::RelayHealthCheck;
pub use result::RelayPollResult;
pub use status::RelayStatus;
