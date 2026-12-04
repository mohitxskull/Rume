//! Runtime-service adapters for the transactional outbox.

use std::time::Duration;

use rume_foundation::runtime::{
    BoxFuture, RuntimeError, RuntimeHandle, RuntimeService, RuntimeStatus,
};

use super::relay::{DrainOutcome, OutboxRelay};
use super::repository::OutboxRepository;

/// Supervised wrapper around an [`OutboxRelay`] polling loop.
///
/// Register it with a [`rume_foundation::runtime::RuntimeSupervisor`] to get
/// ordered startup and reverse-order drain alongside job workers and other
/// runtime services.
#[derive(Debug)]
pub struct OutboxRelayService<R: OutboxRepository> {
    relay: OutboxRelay<R>,
    interval: Duration,
}

impl<R: OutboxRepository> OutboxRelayService<R> {
    /// Wraps `relay`, polling at `interval`.
    pub fn new(relay: OutboxRelay<R>, interval: Duration) -> Self {
        Self { relay, interval }
    }

    /// Returns the wrapped relay.
    pub fn relay(&self) -> &OutboxRelay<R> {
        &self.relay
    }
}

impl<R: OutboxRepository> RuntimeService for OutboxRelayService<R> {
    fn name(&self) -> &'static str {
        "outbox-relay"
    }

    fn role(&self) -> rume_foundation::runtime::RuntimeRole {
        rume_foundation::runtime::RuntimeRole::Relay
    }

    fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
        let relay = self.relay.clone();
        let interval = self.interval;
        Box::pin(async move {
            // Why: `OutboxRelayHandle` owns drain plus join under ONE absolute deadline;
            // applying `timeout` to each step separately could take up to `2 * timeout`.
            let handle = relay.start_owned(interval);
            Ok(RuntimeHandle::new("outbox-relay", move |timeout| {
                Box::pin(async move {
                    match handle.shutdown_outcome(timeout).await {
                        DrainOutcome::Drained => true,
                        DrainOutcome::TimedOut => false,
                        // Why: `RuntimeHandle` can only report `bool`, so surface a
                        // fatal drain error in the logs instead of silently returning
                        // `false` indistinguishable from a timeout.
                        DrainOutcome::Failed(err) => {
                            tracing::error!(error = %err, "Outbox relay failed to drain due to repository error");
                            false
                        }
                    }
                })
            }))
        })
    }

    fn status(&self) -> RuntimeStatus {
        if self.relay.status().is_stopping {
            RuntimeStatus::Draining
        } else {
            RuntimeStatus::Running
        }
    }
}
