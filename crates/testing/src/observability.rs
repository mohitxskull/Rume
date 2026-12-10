//! Log capture and metrics assertions.

use std::future::Future;
use std::io::Write;
use std::sync::{Arc, Mutex};

#[cfg(feature = "metrics")]
use rume_observability::MetricsRegistry;
use tracing_subscriber::fmt::MakeWriter;

/// Shared log buffer written by the capturing subscriber.
#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|e| std::io::Error::other(e.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Runs `future` while capturing its tracing output.
///
/// Returns the future's output and one string per emitted log line.
pub async fn capture_logs<F: Future>(future: F) -> (F::Output, Vec<String>) {
    use tracing::instrument::WithSubscriber;

    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .finish();
    let output = future.with_subscriber(subscriber).await;
    let logs =
        String::from_utf8_lossy(&buffer.0.lock().unwrap_or_else(|poison| poison.into_inner()))
            .lines()
            .map(str::to_owned)
            .collect();
    (output, logs)
}

/// Assertions over a [`MetricsRegistry`] snapshot.
#[cfg(feature = "metrics")]
pub trait MetricsRegistryAssertions {
    /// Asserts the named metric exists.
    fn assert_has_metric(&self, name: &str);
    /// Asserts a `u64` counter/sum data point equals `expected`.
    fn assert_counter(&self, name: &str, attrs: &[(&str, &str)], expected: u64);
    /// Asserts an `f64` gauge data point equals `expected`.
    fn assert_gauge(&self, name: &str, attrs: &[(&str, &str)], expected: f64);
}

#[cfg(feature = "metrics")]
impl MetricsRegistryAssertions for MetricsRegistry {
    fn assert_has_metric(&self, name: &str) {
        let snapshot = self.snapshot();
        assert!(
            snapshot.has_metric(name),
            "expected metric '{name}' to be recorded"
        );
    }

    fn assert_counter(&self, name: &str, attrs: &[(&str, &str)], expected: u64) {
        let snapshot = self.snapshot();
        let actual = snapshot.counter_u64(name, attrs);
        assert_eq!(
            actual,
            Some(expected),
            "expected counter '{name}'{attrs:?} to equal {expected}, got {actual:?}"
        );
    }

    fn assert_gauge(&self, name: &str, attrs: &[(&str, &str)], expected: f64) {
        let snapshot = self.snapshot();
        let actual = snapshot.gauge_f64(name, attrs);
        assert_eq!(
            actual,
            Some(expected),
            "expected gauge '{name}'{attrs:?} to equal {expected}, got {actual:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capture_logs_collects_events_from_the_future() {
        let (result, logs) = capture_logs(async {
            tracing::info!(answer = 42, "hello");
            tracing::debug!("hidden by default level");
            7
        })
        .await;
        assert_eq!(result, 7);
        assert!(logs.iter().any(|line| line.contains("hello")), "{logs:?}");
    }

    #[cfg(feature = "metrics")]
    #[test]
    fn metrics_assertions_read_the_registry_snapshot() {
        let registry = MetricsRegistry::standalone(Default::default());
        registry.record_http_request("GET", 200, std::time::Duration::from_millis(5));
        registry.assert_has_metric("http_requests_total");
        registry.assert_counter(
            "http_requests_total",
            &[
                ("method", "GET"),
                ("status", "200"),
                ("route", "<unmatched>"),
            ],
            1,
        );
    }
}
