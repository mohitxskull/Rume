/// Result of an outbox relay polling pass, reporting counts for published messages,
/// retry-scheduled messages, and failed state transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelayPollResult {
    /// Number of claimed messages successfully dispatched and transitioned to published status.
    pub published: usize,
    /// Number of claimed messages whose dispatch failed and retry/dead-failure was scheduled.
    pub retried: usize,
    /// Number of messages where repository state transition failed (e.g. lease expired or database failure).
    pub failed_transitions: usize,
}

impl RelayPollResult {
    /// Returns true if no state transition failures occurred during this polling pass.
    pub fn is_success(&self) -> bool {
        self.failed_transitions == 0
    }

    /// Returns the total number of claimed messages processed during this pass.
    pub fn total_processed(&self) -> usize {
        self.published + self.retried + self.failed_transitions
    }
}

impl std::ops::Deref for RelayPollResult {
    type Target = usize;
    fn deref(&self) -> &Self::Target {
        &self.published
    }
}

impl PartialEq<usize> for RelayPollResult {
    fn eq(&self, other: &usize) -> bool {
        self.published == *other && self.failed_transitions == 0
    }
}

impl PartialEq<RelayPollResult> for usize {
    fn eq(&self, other: &RelayPollResult) -> bool {
        *self == other.published && other.failed_transitions == 0
    }
}
