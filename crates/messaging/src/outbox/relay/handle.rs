//! Supervising handle for a started [`OutboxRelay`] polling loop.

use std::time::Duration;

use crate::outbox::error::OutboxError;
use crate::outbox::repository::OutboxRepository;

use super::engine::{DrainOutcome, OutboxRelay};

/// Handle to a spawned [`OutboxRelay`] polling loop.
///
/// Encapsulates the two-phase shutdown the old detached [`tokio::task::JoinHandle`]
/// could not: stop polling, drain pending messages, join the loop - all within one
/// timeout budget.
#[derive(Debug)]
pub struct OutboxRelayHandle<R: OutboxRepository> {
    relay: OutboxRelay<R>,
    task: tokio::task::JoinHandle<()>,
}

impl<R: OutboxRepository> OutboxRelayHandle<R> {
    pub(super) fn new(relay: OutboxRelay<R>, task: tokio::task::JoinHandle<()>) -> Self {
        Self { relay, task }
    }

    /// Returns the join handle of the background polling loop.
    pub fn task(&self) -> &tokio::task::JoinHandle<()> {
        &self.task
    }

    /// Returns the relay this handle supervises (for status or health checks).
    pub fn relay(&self) -> &OutboxRelay<R> {
        &self.relay
    }

    /// Stops polling, drains pending messages, and joins the loop within one `timeout` budget.
    ///
    /// Returns `true` only when the outbox drained and the polling loop joined cleanly.
    pub async fn shutdown(self, timeout: Duration) -> bool {
        self.shutdown_outcome(timeout).await.is_drained()
    }

    /// Same as [`Self::shutdown`] but preserves the drain outcome and any fatal error.
    pub async fn shutdown_outcome(mut self, timeout: Duration) -> DrainOutcome {
        let deadline = tokio::time::Instant::now() + timeout;

        let drain = self
            .relay
            .try_drain_outcome(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .await;

        // Why: one absolute deadline shared by drain and join, so a slow drain can never
        // make the caller wait `timeout` twice.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let joined = match tokio::time::timeout(remaining, &mut self.task).await {
            Ok(Ok(())) => Ok(true),
            Ok(Err(err)) => {
                // A panicked poll loop must not be reported as a clean drain.
                Err(OutboxError::Repository(format!(
                    "outbox relay poll task failed: {err}"
                )))
            }
            Err(_) => {
                // Why: timeout only cancels the wait, not the detached task.
                self.task.abort();
                Ok(false)
            }
        };

        match (drain, joined) {
            (Err(err), _) => DrainOutcome::Failed(err),
            (Ok(_), Err(err)) => DrainOutcome::Failed(err),
            (Ok(outcome), Ok(true)) => outcome,
            (Ok(_), Ok(false)) => DrainOutcome::TimedOut,
        }
    }
}

impl<R: OutboxRepository> Drop for OutboxRelayHandle<R> {
    fn drop(&mut self) {
        // Why: a handle dropped without `shutdown()` must not leave the polling
        // loop running detached. Aborting a finished task is a no-op.
        self.task.abort();
    }
}
