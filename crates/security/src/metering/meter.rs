//! Usage metering traits, records, and in-memory implementation.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Pinned boxed future returned by async [`UsageMeter`] and [`BillingSink`] operations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors returned by [`UsageMeter`] and [`BillingSink`] operations.
#[derive(Debug, Error)]
pub enum MeteringError {
    /// Underlying storage error.
    #[error("usage metering store error: {0}")]
    Store(String),

    /// Billing sink export failure.
    #[error("billing sink export error: {0}")]
    BillingSink(String),
}

/// Aggregated usage record exported to a [`BillingSink`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// Tenant identifier.
    pub tenant_id: String,
    /// Metered metric name (e.g. `"api_requests"`, `"storage_bytes"`).
    pub metric: String,
    /// Aggregated quantity since the last flush.
    pub quantity: u64,
    /// Unix epoch timestamp in seconds when the batch was recorded/flushed.
    pub recorded_at: u64,
}

/// Downstream billing exporter invoked by [`UsageMeter::flush`].
pub trait BillingSink: Send + Sync + 'static {
    /// Exports a batch of aggregated usage records.
    fn export_batch<'a>(
        &'a self,
        records: &'a [UsageRecord],
    ) -> BoxFuture<'a, Result<(), MeteringError>>;
}

/// Tenant-scoped usage metering contract.
pub trait UsageMeter: Send + Sync + 'static {
    /// Increments the usage counter for `(tenant_id, metric)` by `quantity`.
    fn record_usage<'a>(
        &'a self,
        tenant_id: &'a str,
        metric: &'a str,
        quantity: u64,
    ) -> BoxFuture<'a, Result<(), MeteringError>>;

    /// Returns the current un-flushed usage total for `(tenant_id, metric)`.
    fn get_usage<'a>(
        &'a self,
        tenant_id: &'a str,
        metric: &'a str,
    ) -> BoxFuture<'a, Result<u64, MeteringError>>;

    /// Exports all non-zero counters to `sink` and checkpoints/resets the
    /// exported quantities, returning the number of records exported.
    fn flush<'a>(
        &'a self,
        sink: &'a dyn BillingSink,
    ) -> BoxFuture<'a, Result<usize, MeteringError>>;
}

/// Thread-safe in-memory [`UsageMeter`].
#[derive(Debug)]
pub struct InMemoryUsageMeter {
    counters: Mutex<BTreeMap<(String, String), u64>>,
    flush_lock: tokio::sync::Mutex<()>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Default for InMemoryUsageMeter {
    fn default() -> Self {
        Self {
            counters: Mutex::default(),
            flush_lock: tokio::sync::Mutex::new(()),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }
}

impl InMemoryUsageMeter {
    /// Creates an empty in-memory usage meter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses `clock` for record timestamps.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl UsageMeter for InMemoryUsageMeter {
    fn record_usage<'a>(
        &'a self,
        tenant_id: &'a str,
        metric: &'a str,
        quantity: u64,
    ) -> BoxFuture<'a, Result<(), MeteringError>> {
        Box::pin(async move {
            if quantity == 0 {
                return Ok(());
            }
            let mut guard = self
                .counters
                .lock()
                .map_err(|e| MeteringError::Store(format!("lock poisoned: {e}")))?;
            let entry = guard
                .entry((tenant_id.to_string(), metric.to_string()))
                .or_insert(0);
            *entry = entry.saturating_add(quantity);
            Ok(())
        })
    }

    fn get_usage<'a>(
        &'a self,
        tenant_id: &'a str,
        metric: &'a str,
    ) -> BoxFuture<'a, Result<u64, MeteringError>> {
        Box::pin(async move {
            let guard = self
                .counters
                .lock()
                .map_err(|e| MeteringError::Store(format!("lock poisoned: {e}")))?;
            Ok(guard
                .get(&(tenant_id.to_string(), metric.to_string()))
                .copied()
                .unwrap_or(0))
        })
    }

    fn flush<'a>(
        &'a self,
        sink: &'a dyn BillingSink,
    ) -> BoxFuture<'a, Result<usize, MeteringError>> {
        Box::pin(async move {
            // Why: serialize concurrent `flush()` calls so two tasks cannot
            // snapshot and export the same counters or double-subtract newly
            // arrived events (`RC-15`).
            let _flush_guard = self.flush_lock.lock().await;

            let now = self.clock.now().timestamp().max(0) as u64;
            let records: Vec<UsageRecord> = {
                let guard = self
                    .counters
                    .lock()
                    .map_err(|e| MeteringError::Store(format!("lock poisoned: {e}")))?;
                guard
                    .iter()
                    .filter(|&(_, &qty)| qty > 0)
                    .map(|((tenant_id, metric), &quantity)| UsageRecord {
                        tenant_id: tenant_id.clone(),
                        metric: metric.clone(),
                        quantity,
                        recorded_at: now,
                    })
                    .collect()
            };

            if records.is_empty() {
                return Ok(0);
            }

            // Export before checkpointing so a sink failure never drops usage.
            sink.export_batch(&records).await?;

            let mut guard = self
                .counters
                .lock()
                .map_err(|e| MeteringError::Store(format!("lock poisoned: {e}")))?;
            for rec in &records {
                let key = (rec.tenant_id.clone(), rec.metric.clone());
                if let Some(current) = guard.get_mut(&key) {
                    *current = current.saturating_sub(rec.quantity);
                    if *current == 0 {
                        guard.remove(&key);
                    }
                }
            }

            Ok(records.len())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct SlowRecordingSink {
        total_exported: AtomicU64,
    }

    impl SlowRecordingSink {
        fn new() -> Self {
            Self {
                total_exported: AtomicU64::new(0),
            }
        }
    }

    impl BillingSink for SlowRecordingSink {
        fn export_batch<'a>(
            &'a self,
            records: &'a [UsageRecord],
        ) -> BoxFuture<'a, Result<(), MeteringError>> {
            let sum: u64 = records.iter().map(|r| r.quantity).sum();
            Box::pin(async move {
                // Yield so an unguarded concurrent flush overlaps export_batch before checkpointing.
                tokio::task::yield_now().await;
                self.total_exported.fetch_add(sum, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn flush_stamps_records_with_the_injected_clock() {
        struct CapturingSink(std::sync::Mutex<Vec<u64>>);

        impl BillingSink for CapturingSink {
            fn export_batch<'a>(
                &'a self,
                records: &'a [UsageRecord],
            ) -> BoxFuture<'a, Result<(), MeteringError>> {
                self.0
                    .lock()
                    .expect("sink lock")
                    .extend(records.iter().map(|r| r.recorded_at));
                Box::pin(async { Ok(()) })
            }
        }

        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let now = clock.now().timestamp().max(0) as u64;
        let meter = InMemoryUsageMeter::new().with_clock(clock.clone());
        meter
            .record_usage("tenant-1", "api_requests", 1)
            .await
            .expect("record_usage");

        let sink = CapturingSink(std::sync::Mutex::new(Vec::new()));
        assert_eq!(meter.flush(&sink).await.expect("flush"), 1);
        assert_eq!(
            *sink.0.lock().expect("sink lock"),
            vec![now],
            "recorded_at must come from the injected clock"
        );
    }

    #[tokio::test]
    async fn concurrent_flushes_are_serialized_and_do_not_double_bill() {
        let meter = Arc::new(InMemoryUsageMeter::new());
        meter
            .record_usage("tenant-1", "api_requests", 42)
            .await
            .expect("record_usage");

        let sink = Arc::new(SlowRecordingSink::new());
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let m1 = Arc::clone(&meter);
        let s1 = Arc::clone(&sink);
        let b1 = Arc::clone(&barrier);
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            m1.flush(s1.as_ref()).await
        });

        let m2 = Arc::clone(&meter);
        let s2 = Arc::clone(&sink);
        let b2 = Arc::clone(&barrier);
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            m2.flush(s2.as_ref()).await
        });

        let r1 = t1.await.expect("task 1").expect("flush 1");
        let r2 = t2.await.expect("task 2").expect("flush 2");

        assert_eq!(
            r1 + r2,
            1,
            "exactly one flush should export the single counter record"
        );
        assert_eq!(
            sink.total_exported.load(Ordering::SeqCst),
            42,
            "concurrent flushes must not double-bill recorded usage"
        );
        assert_eq!(
            meter
                .get_usage("tenant-1", "api_requests")
                .await
                .expect("get_usage"),
            0
        );
    }
}
