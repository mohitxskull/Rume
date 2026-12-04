use std::collections::BTreeMap;
use std::fmt::Debug;
use std::pin::Pin;

use crate::outbox::repository::OutboxRepository;
use rume_foundation::health::{HealthCheck, HealthCheckResult, HealthStatus};

use super::engine::OutboxRelay;

/// Health check implementation for an [`OutboxRelay`].
pub struct RelayHealthCheck<R: OutboxRepository> {
    name: String,
    relay: OutboxRelay<R>,
}

impl<R: OutboxRepository> RelayHealthCheck<R> {
    pub(super) fn new(name: impl Into<String>, relay: OutboxRelay<R>) -> Self {
        Self {
            name: name.into(),
            relay,
        }
    }
}

impl<R: OutboxRepository> Clone for RelayHealthCheck<R> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            relay: self.relay.clone(),
        }
    }
}

impl<R: OutboxRepository> Debug for RelayHealthCheck<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayHealthCheck")
            .field("name", &self.name)
            .field("status", &self.relay.status())
            .finish()
    }
}

impl<R: OutboxRepository> HealthCheck for RelayHealthCheck<R> {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&self) -> Pin<Box<dyn std::future::Future<Output = HealthCheckResult> + Send>> {
        let name = self.name.clone();
        let relay = self.relay.clone();

        Box::pin(async move {
            let status = relay.status();
            let mut meta = BTreeMap::new();
            meta.insert(
                "is_stopping".to_string(),
                serde_json::json!(status.is_stopping),
            );
            meta.insert(
                "consecutive_errors".to_string(),
                serde_json::json!(status.consecutive_errors),
            );
            meta.insert(
                "total_errors".to_string(),
                serde_json::json!(status.total_errors),
            );
            meta.insert(
                "failed_transitions".to_string(),
                serde_json::json!(status.failed_transitions),
            );
            meta.insert(
                "is_healthy".to_string(),
                serde_json::json!(status.is_healthy),
            );
            if let Some(err) = &status.last_error {
                meta.insert("last_error".to_string(), serde_json::json!(err));
            }

            if status.is_stopping {
                HealthCheckResult {
                    name,
                    status: HealthStatus::Warning,
                    message: "outbox relay is stopping".to_string(),
                    meta,
                    cached: false,
                    duration_ms: None,
                }
            } else if status.consecutive_errors >= 5 {
                HealthCheckResult {
                    name,
                    status: HealthStatus::Failed,
                    message: format!(
                        "outbox relay exceeded error threshold (consecutive_errors: {})",
                        status.consecutive_errors
                    ),
                    meta,
                    cached: false,
                    duration_ms: None,
                }
            } else if status.consecutive_errors > 0 {
                HealthCheckResult {
                    name,
                    status: HealthStatus::Warning,
                    message: format!(
                        "outbox relay experiencing transient errors: {}",
                        status.last_error.as_deref().unwrap_or("unknown")
                    ),
                    meta,
                    cached: false,
                    duration_ms: None,
                }
            } else {
                HealthCheckResult {
                    name,
                    status: HealthStatus::Ok,
                    message: "outbox relay healthy".to_string(),
                    meta,
                    cached: false,
                    duration_ms: None,
                }
            }
        })
    }
}
