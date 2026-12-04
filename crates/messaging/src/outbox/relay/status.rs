/// Operational health and telemetry summary for an [`OutboxRelay`](super::OutboxRelay).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RelayStatus {
    /// Whether the relay has been requested to stop.
    pub is_stopping: bool,
    /// Number of consecutive polling or dispatch errors encountered.
    pub consecutive_errors: u32,
    /// Lifetime total polling or repository errors encountered.
    pub total_errors: u64,
    /// Lifetime failed message state transitions (e.g. missing lease tokens or lost leases).
    pub failed_transitions: u64,
    /// Lifetime total published messages hard-deleted or archived by the background sweeper.
    pub total_purged: u64,
    /// Most recent operational error message, if any.
    pub last_error: Option<String>,
    /// Whether the relay is considered healthy (`consecutive_errors < 5`).
    pub is_healthy: bool,
}
