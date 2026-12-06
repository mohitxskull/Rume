use std::time::Duration;

/// Configuration for the outbox published message sweeper.
#[derive(Debug, Clone)]
pub struct OutboxSweeperConfig {
    /// Retention age in seconds: messages marked as published older than this are purged.
    pub retention_secs: u64,
    /// Maximum number of messages to purge in a single batch pass.
    pub batch_size: usize,
    /// Interval between background sweeper passes.
    pub interval: Duration,
}

impl Default for OutboxSweeperConfig {
    fn default() -> Self {
        Self {
            retention_secs: 86400, // 24 hours
            batch_size: 500,
            interval: Duration::from_secs(300), // 5 minutes
        }
    }
}

/// Configuration for the outbox relay background processor.
#[derive(Debug, Clone)]
pub struct OutboxRelayConfig {
    /// Maximum number of messages claimed and dispatched per batch.
    pub batch_size: usize,
    /// Duration in milliseconds for which claimed messages are leased to this relay.
    pub lease_duration_ms: u64,
    /// Polling interval between relay loop passes.
    pub poll_interval: Duration,
    /// Maximum number of dispatch retries before transitioning a message to failed.
    pub max_retries: u32,
    /// Optional per-message dispatch timeout (default: `Some(30s)`).
    pub dispatch_timeout: Option<Duration>,
}

impl Default for OutboxRelayConfig {
    fn default() -> Self {
        Self {
            batch_size: 50,
            lease_duration_ms: 30_000,
            poll_interval: Duration::from_millis(500),
            max_retries: 5,
            dispatch_timeout: Some(Duration::from_secs(30)),
        }
    }
}

impl OutboxRelayConfig {
    /// Sets a custom retry limit before a message is marked as failed.
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Sets an optional per-message dispatch timeout.
    pub fn with_dispatch_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.dispatch_timeout = timeout;
        self
    }
}
