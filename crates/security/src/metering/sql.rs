//! SQL-backed [`UsageMeter`] across SQLite, PostgreSQL, and MySQL.

use std::sync::Arc;

use crate::sql;
use rume_data::persistence::migration::{Migration, Migrator};
use rume_data::persistence::{
    DatabaseBackend, DatabaseTransaction, DbValue, DialectAssets, SqlDialect,
};

use super::meter::{BillingSink, BoxFuture, MeteringError, UsageMeter, UsageRecord};

const CURRENT_WINDOW: &str = "current";
const CURRENT_PERIOD_START: &str = "1970-01-01T00:00:00Z";
const MYSQL_CURRENT_PERIOD_START: &str = "1970-01-01 00:00:00";

/// Migration identifier for the usage metering tables.
pub const USAGE_METERING_MIGRATION_ID: &str = "20261204_104_rume_usage_metering";

/// Every SQL asset of the usage-metering store, one set per dialect.
#[derive(Clone, Copy)]
struct UsageMeteringSql {
    schema: &'static str,
    increment: &'static str,
    get: &'static str,
    batch_list_pending: &'static str,
    batch_claim: &'static str,
    list_nonzero: &'static str,
    decrement: &'static str,
    batch_insert: &'static str,
    batch_mark_exported: &'static str,
    batch_release_claim: &'static str,
}

static USAGE_METERING_SQL: DialectAssets<UsageMeteringSql> = DialectAssets::new(
    UsageMeteringSql {
        schema: sql::PG_USAGE_METERING_SCHEMA,
        increment: sql::PG_USAGE_METERING_INCREMENT,
        get: sql::PG_USAGE_METERING_GET,
        batch_list_pending: sql::PG_USAGE_METERING_BATCH_LIST_PENDING,
        batch_claim: sql::PG_USAGE_METERING_BATCH_CLAIM,
        list_nonzero: sql::PG_USAGE_METERING_LIST_NONZERO,
        decrement: sql::PG_USAGE_METERING_DECREMENT,
        batch_insert: sql::PG_USAGE_METERING_BATCH_INSERT,
        batch_mark_exported: sql::PG_USAGE_METERING_BATCH_MARK_EXPORTED,
        batch_release_claim: sql::PG_USAGE_METERING_BATCH_RELEASE_CLAIM,
    },
    UsageMeteringSql {
        schema: sql::MYSQL_USAGE_METERING_SCHEMA,
        increment: sql::MYSQL_USAGE_METERING_INCREMENT,
        get: sql::MYSQL_USAGE_METERING_GET,
        batch_list_pending: sql::MYSQL_USAGE_METERING_BATCH_LIST_PENDING,
        batch_claim: sql::MYSQL_USAGE_METERING_BATCH_CLAIM,
        list_nonzero: sql::MYSQL_USAGE_METERING_LIST_NONZERO,
        decrement: sql::MYSQL_USAGE_METERING_DECREMENT,
        batch_insert: sql::MYSQL_USAGE_METERING_BATCH_INSERT,
        batch_mark_exported: sql::MYSQL_USAGE_METERING_BATCH_MARK_EXPORTED,
        batch_release_claim: sql::MYSQL_USAGE_METERING_BATCH_RELEASE_CLAIM,
    },
    UsageMeteringSql {
        schema: sql::SQLITE_USAGE_METERING_SCHEMA,
        increment: sql::SQLITE_USAGE_METERING_INCREMENT,
        get: sql::SQLITE_USAGE_METERING_GET,
        batch_list_pending: sql::SQLITE_USAGE_METERING_BATCH_LIST_PENDING,
        batch_claim: sql::SQLITE_USAGE_METERING_BATCH_CLAIM,
        list_nonzero: sql::SQLITE_USAGE_METERING_LIST_NONZERO,
        decrement: sql::SQLITE_USAGE_METERING_DECREMENT,
        batch_insert: sql::SQLITE_USAGE_METERING_BATCH_INSERT,
        batch_mark_exported: sql::SQLITE_USAGE_METERING_BATCH_MARK_EXPORTED,
        batch_release_claim: sql::SQLITE_USAGE_METERING_BATCH_RELEASE_CLAIM,
    },
);

/// Returns the usage-metering schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    vec![Migration::from_sql(
        USAGE_METERING_MIGRATION_ID,
        "Initialize Rume usage metering tables",
        USAGE_METERING_SQL.for_dialect(dialect).schema,
    )]
}

fn period_start_for_dialect(dialect: SqlDialect) -> &'static str {
    // Why: MySQL 8.0+ strict mode rejects RFC 3339 `T`/`Z` literals in `DATETIME(6)`
    // columns (`RC-15`), so MySQL receives `"YYYY-MM-DD HH:MM:SS"` while Postgres/SQLite
    // keep the ISO-8601 UTC timestamp.
    match dialect {
        SqlDialect::MySql => MYSQL_CURRENT_PERIOD_START,
        SqlDialect::Postgres | SqlDialect::Sqlite => CURRENT_PERIOD_START,
    }
}

fn counter_id(tenant_id: &str, metric: &str) -> String {
    // Why: length-prefixed framing (`<tlen>:<tid>:<mlen>:<metric>:<window>`)
    // prevents colon-split collisions such as `("a:b", "c")` vs `("a", "b:c")` (`RC-06`).
    format!(
        "{}:{tenant_id}:{}:{metric}:{CURRENT_WINDOW}",
        tenant_id.len(),
        metric.len()
    )
}

/// Persistent SQL [`UsageMeter`] across SQLite, PostgreSQL, and MySQL.
#[derive(Debug, Clone)]
pub struct SqlUsageMeter<B: DatabaseBackend> {
    backend: Arc<B>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl<B: DatabaseBackend> SqlUsageMeter<B> {
    /// Creates a new [`SqlUsageMeter`] backed by `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for record timestamps.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Runs the usage-metering migrations and returns a meter over `backend`.
    pub async fn from_migrated(backend: Arc<B>) -> Result<Self, MeteringError> {
        Migrator::new()
            .add_migrations(migrations(backend.dialect()))
            .run_pending_backend(backend.as_ref())
            .await
            .map_err(|e| MeteringError::Store(e.to_string()))?;
        Ok(Self::new(backend))
    }
}

impl<B: DatabaseBackend> UsageMeter for SqlUsageMeter<B> {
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
            let qty_i64 = i64::try_from(quantity).map_err(|e| {
                MeteringError::Store(format!("usage quantity exceeds i64::MAX: {e}"))
            })?;
            let id = counter_id(tenant_id, metric);
            let stmt = USAGE_METERING_SQL
                .for_dialect(self.backend.dialect())
                .increment;
            let params = [
                DbValue::from(id),
                DbValue::from(tenant_id),
                DbValue::from(metric),
                DbValue::from(CURRENT_WINDOW),
                DbValue::from(qty_i64),
                DbValue::from(period_start_for_dialect(self.backend.dialect())),
            ];
            self.backend
                .execute_params(stmt, &params)
                .await
                .map(|_| ())
                .map_err(|e| MeteringError::Store(e.to_string()))
        })
    }

    fn get_usage<'a>(
        &'a self,
        tenant_id: &'a str,
        metric: &'a str,
    ) -> BoxFuture<'a, Result<u64, MeteringError>> {
        Box::pin(async move {
            let id = counter_id(tenant_id, metric);
            let stmt = USAGE_METERING_SQL.for_dialect(self.backend.dialect()).get;
            let row = self
                .backend
                .fetch_optional(stmt, &[DbValue::from(id)])
                .await
                .map_err(|e| MeteringError::Store(e.to_string()))?;
            match row {
                Some(r) => {
                    let count: i64 = r
                        .get("count")
                        .map_err(|e| MeteringError::Store(e.to_string()))?;
                    Ok(u64::try_from(count.max(0)).unwrap_or(0))
                }
                None => Ok(0),
            }
        })
    }

    fn flush<'a>(
        &'a self,
        sink: &'a dyn BillingSink,
    ) -> BoxFuture<'a, Result<usize, MeteringError>> {
        Box::pin(async move {
            const BATCH_CLAIM_LEASE_MS: i64 = 60_000;
            let dialect = self.backend.dialect();
            let claim_token = rume_foundation::id::uuid_v4().to_string();

            // Phase 1 (short DB transaction — ZERO network I/O):
            // Why: decoupling DB locks from `BillingSink` network I/O prevents a slow
            // billing RPC from holding SQLite's RESERVED write lock or Postgres/MySQL
            // `FOR UPDATE` row locks and blocking concurrent `record_usage()` calls (`RC-04`).
            // Atomically claim any previously unexported pending batches, snapshot & decrement
            // non-zero counters into a new claimed `rume_usage_export_batches` row, and commit.
            let tx = self
                .backend
                .begin_immediate_transaction()
                .await
                .map_err(|e| MeteringError::Store(e.to_string()))?;

            let mut batches_to_export: Vec<(String, Vec<UsageRecord>)> = Vec::new();

            let pending_stmt = USAGE_METERING_SQL.for_dialect(dialect).batch_list_pending;
            let pending_rows = match tx.fetch_all(pending_stmt, &[]).await {
                Ok(rows) => rows,
                Err(e) => {
                    let _ = tx.rollback().await;
                    return Err(MeteringError::Store(e.to_string()));
                }
            };
            let claim_stmt = USAGE_METERING_SQL.for_dialect(dialect).batch_claim;
            for row in &pending_rows {
                let batch_id: String = match row.get("batch_id") {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.rollback().await;
                        return Err(MeteringError::Store(e.to_string()));
                    }
                };
                let payload_json: String = match row.get("payload_json") {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.rollback().await;
                        return Err(MeteringError::Store(e.to_string()));
                    }
                };
                let records: Vec<UsageRecord> = match serde_json::from_str(&payload_json) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.rollback().await;
                        return Err(MeteringError::Store(format!(
                            "corrupt usage export batch '{batch_id}': {e}"
                        )));
                    }
                };
                if let Err(e) = tx
                    .execute_params(
                        claim_stmt,
                        &[
                            DbValue::from(claim_token.as_str()),
                            DbValue::from(BATCH_CLAIM_LEASE_MS),
                            DbValue::from(batch_id.as_str()),
                        ],
                    )
                    .await
                {
                    let _ = tx.rollback().await;
                    return Err(MeteringError::Store(e.to_string()));
                }
                batches_to_export.push((batch_id, records));
            }

            let list_stmt = USAGE_METERING_SQL.for_dialect(dialect).list_nonzero;
            let rows = match tx.fetch_all(list_stmt, &[]).await {
                Ok(rows) => rows,
                Err(e) => {
                    let _ = tx.rollback().await;
                    return Err(MeteringError::Store(e.to_string()));
                }
            };

            if !rows.is_empty() {
                let now = self.clock.now().timestamp().max(0) as u64;
                let mut ids_and_records = Vec::with_capacity(rows.len());
                for row in &rows {
                    let parsed = (|| -> Result<(String, String, String, i64), MeteringError> {
                        let id: String = row
                            .get("id")
                            .map_err(|e| MeteringError::Store(e.to_string()))?;
                        let tenant_id: String = row
                            .get("tenant_id")
                            .map_err(|e| MeteringError::Store(e.to_string()))?;
                        let metric: String = row
                            .get("metric")
                            .map_err(|e| MeteringError::Store(e.to_string()))?;
                        let count: i64 = row
                            .get("count")
                            .map_err(|e| MeteringError::Store(e.to_string()))?;
                        Ok((id, tenant_id, metric, count))
                    })();
                    let (id, tenant_id, metric, count) = match parsed {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = tx.rollback().await;
                            return Err(err);
                        }
                    };
                    let quantity = u64::try_from(count.max(0)).unwrap_or(0);
                    if quantity > 0 {
                        ids_and_records.push((
                            id,
                            count,
                            UsageRecord {
                                tenant_id,
                                metric,
                                quantity,
                                recorded_at: now,
                            },
                        ));
                    }
                }

                if !ids_and_records.is_empty() {
                    let dec_stmt = USAGE_METERING_SQL.for_dialect(dialect).decrement;
                    for (id, count, _) in &ids_and_records {
                        let params = [
                            DbValue::from(*count),
                            DbValue::from(*count),
                            DbValue::from(id.as_str()),
                        ];
                        if let Err(err) = tx.execute_params(dec_stmt, &params).await {
                            let _ = tx.rollback().await;
                            return Err(MeteringError::Store(err.to_string()));
                        }
                    }

                    let records: Vec<UsageRecord> =
                        ids_and_records.into_iter().map(|(_, _, r)| r).collect();
                    let payload_json = match serde_json::to_string(&records) {
                        Ok(j) => j,
                        Err(err) => {
                            let _ = tx.rollback().await;
                            return Err(MeteringError::Store(err.to_string()));
                        }
                    };
                    let batch_id = rume_foundation::id::uuid_v4().to_string();
                    let insert_batch_stmt = USAGE_METERING_SQL.for_dialect(dialect).batch_insert;
                    if let Err(err) = tx
                        .execute_params(
                            insert_batch_stmt,
                            &[
                                DbValue::from(batch_id.as_str()),
                                DbValue::from(payload_json.as_str()),
                                DbValue::from(claim_token.as_str()),
                                DbValue::from(BATCH_CLAIM_LEASE_MS),
                            ],
                        )
                        .await
                    {
                        let _ = tx.rollback().await;
                        return Err(MeteringError::Store(err.to_string()));
                    }
                    batches_to_export.push((batch_id, records));
                }
            }

            tx.commit()
                .await
                .map_err(|e| MeteringError::Store(e.to_string()))?;

            if batches_to_export.is_empty() {
                return Ok(0);
            }

            // Phase 2 (OUTSIDE any DB transaction): export each claimed batch to `sink`.
            let mark_exported_stmt = USAGE_METERING_SQL.for_dialect(dialect).batch_mark_exported;
            let release_claim_stmt = USAGE_METERING_SQL.for_dialect(dialect).batch_release_claim;

            let mut exported_records = 0usize;
            for (idx, (batch_id, records)) in batches_to_export.iter().enumerate() {
                if let Err(err) = sink.export_batch(records).await {
                    // Release claims on the failed batch and any remaining claimed batches
                    // fenced by `claim_token` so a stalled worker whose lease expired can
                    // never clear another replica's active claim (`RC-04a`).
                    for (pending_id, _) in &batches_to_export[idx..] {
                        let _ = self
                            .backend
                            .execute_params(
                                release_claim_stmt,
                                &[
                                    DbValue::from(pending_id.as_str()),
                                    DbValue::from(claim_token.as_str()),
                                ],
                            )
                            .await;
                    }
                    return Err(err);
                }
                if let Err(e) = self
                    .backend
                    .execute_params(mark_exported_stmt, &[DbValue::from(batch_id.as_str())])
                    .await
                {
                    // Why: release claims on all remaining unexported batches so a DB error
                    // during `mark_exported` does not strand `batches_to_export[idx + 1..]`
                    // for the full 60s claim lease (`RC-38`).
                    for (pending_id, _) in &batches_to_export[idx + 1..] {
                        let _ = self
                            .backend
                            .execute_params(
                                release_claim_stmt,
                                &[
                                    DbValue::from(pending_id.as_str()),
                                    DbValue::from(claim_token.as_str()),
                                ],
                            )
                            .await;
                    }
                    return Err(MeteringError::Store(e.to_string()));
                }
                exported_records += records.len();
            }

            Ok(exported_records)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_id_is_disjoint_for_colon_splits() {
        let left = counter_id("a:b", "c");
        let right = counter_id("a", "b:c");
        assert_ne!(
            left, right,
            "colon-containing tenant_id and metric splits must not collide"
        );
        assert_eq!(left, "3:a:b:1:c:current");
        assert_eq!(right, "1:a:3:b:c:current");
    }

    #[test]
    fn mysql_usage_metering_and_flags_sql_quote_window_and_widen_tenant_id() {
        assert!(
            sql::MYSQL_USAGE_METERING_SCHEMA.contains("`window`"),
            "MySQL usage_metering_schema.sql must backtick-quote reserved keyword `window`"
        );
        assert!(
            !sql::MYSQL_USAGE_METERING_SCHEMA.contains("VARCHAR(36)"),
            "MySQL usage_metering_schema.sql must widen tenant_id from VARCHAR(36) to VARCHAR(128)"
        );
        assert!(
            sql::MYSQL_USAGE_METERING_SCHEMA.contains("VARCHAR(128)"),
            "MySQL usage_metering_schema.sql must use VARCHAR(128) for tenant_id"
        );
        assert!(
            sql::MYSQL_USAGE_METERING_INCREMENT.contains("`window`"),
            "MySQL usage_metering_increment.sql must backtick-quote reserved keyword `window`"
        );
        assert!(
            !sql::MYSQL_FEATURE_FLAGS_SCHEMA.contains("VARCHAR(36)"),
            "MySQL feature_flags_schema.sql must widen tenant_id from VARCHAR(36) to VARCHAR(128)"
        );
        assert!(
            sql::MYSQL_FEATURE_FLAGS_SCHEMA.contains("VARCHAR(128)"),
            "MySQL feature_flags_schema.sql must use VARCHAR(128) for tenant_id"
        );
        assert_eq!(
            period_start_for_dialect(SqlDialect::MySql),
            "1970-01-01 00:00:00"
        );
        assert_eq!(
            period_start_for_dialect(SqlDialect::Postgres),
            "1970-01-01T00:00:00Z"
        );
        assert_eq!(
            period_start_for_dialect(SqlDialect::Sqlite),
            "1970-01-01T00:00:00Z"
        );
    }

    #[test]
    fn postgres_and_sqlite_usage_metering_sql_double_quote_window_keyword() {
        assert!(
            sql::PG_USAGE_METERING_SCHEMA.contains("\"window\""),
            "PostgreSQL usage_metering_schema.sql must double-quote reserved keyword \"window\""
        );
        assert_eq!(
            sql::PG_USAGE_METERING_SCHEMA.matches("\"window\"").count(),
            2,
            "PostgreSQL usage_metering_schema.sql must double-quote \"window\" in both column def and unique index"
        );
        assert!(
            sql::PG_USAGE_METERING_INCREMENT.contains("\"window\""),
            "PostgreSQL usage_metering_increment.sql must double-quote reserved keyword \"window\""
        );
        assert!(
            sql::SQLITE_USAGE_METERING_SCHEMA.contains("\"window\""),
            "SQLite usage_metering_schema.sql must double-quote \"window\""
        );
        assert_eq!(
            sql::SQLITE_USAGE_METERING_SCHEMA
                .matches("\"window\"")
                .count(),
            2,
            "SQLite usage_metering_schema.sql must double-quote \"window\" in both column def and unique index"
        );
        assert!(
            sql::SQLITE_USAGE_METERING_INCREMENT.contains("\"window\""),
            "SQLite usage_metering_increment.sql must double-quote \"window\""
        );
    }

    #[tokio::test]
    async fn concurrent_independent_sql_usage_meters_serialize_flush_without_double_billing() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use rume_data::persistence::{DatabaseConfig, SqliteBackend};
        use tokio::sync::Barrier;

        struct DelayedSink {
            exported: Mutex<Vec<UsageRecord>>,
            fail_next: AtomicBool,
            delay: Duration,
        }

        impl BillingSink for DelayedSink {
            fn export_batch<'a>(
                &'a self,
                records: &'a [UsageRecord],
            ) -> BoxFuture<'a, Result<(), MeteringError>> {
                let records = records.to_vec();
                Box::pin(async move {
                    if !self.delay.is_zero() {
                        tokio::time::sleep(self.delay).await;
                    }
                    if self.fail_next.swap(false, Ordering::SeqCst) {
                        return Err(MeteringError::BillingSink(
                            "transient billing sink error".into(),
                        ));
                    }
                    self.exported.lock().unwrap().extend(records);
                    Ok(())
                })
            }
        }

        let db_dir = tempfile::TempDir::new().expect("temp dir");
        let db_path = db_dir.path().join("metering.sqlite");
        let cfg = DatabaseConfig::new(db_path.to_string_lossy().as_ref()).with_max_connections(4);
        let backend = Arc::new(SqliteBackend::new(&cfg).await.expect("open sqlite"));

        let meter_a = SqlUsageMeter::from_migrated(Arc::clone(&backend))
            .await
            .expect("ensure_schema");
        let meter_b = SqlUsageMeter::new(Arc::clone(&backend));

        // Record initial usage.
        meter_a
            .record_usage("tenant-1", "api_calls", 10)
            .await
            .expect("record 10");
        meter_b
            .record_usage("tenant-1", "api_calls", 5)
            .await
            .expect("record 5");

        // Two independent SqlUsageMeter instances flush concurrently across a Barrier.
        let sink = Arc::new(DelayedSink {
            exported: Mutex::new(Vec::new()),
            fail_next: AtomicBool::new(false),
            delay: Duration::from_millis(30),
        });
        let barrier = Arc::new(Barrier::new(2));

        let m_a = meter_a.clone();
        let s_a = Arc::clone(&sink);
        let b_a = Arc::clone(&barrier);
        let t_a = tokio::spawn(async move {
            b_a.wait().await;
            m_a.flush(s_a.as_ref()).await
        });

        let m_b = meter_b.clone();
        let s_b = Arc::clone(&sink);
        let b_b = Arc::clone(&barrier);
        let t_b = tokio::spawn(async move {
            b_b.wait().await;
            m_b.flush(s_b.as_ref()).await
        });

        // Concurrent increment while flush is in flight.
        let m_inc = meter_a.clone();
        let t_inc = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            m_inc.record_usage("tenant-1", "api_calls", 7).await
        });

        t_a.await.unwrap().expect("flush a");
        t_b.await.unwrap().expect("flush b");
        t_inc.await.unwrap().expect("concurrent increment");

        // Final flush drains any increment that landed after the first two flushes.
        meter_a.flush(sink.as_ref()).await.expect("final flush");

        let total_billed: u64 = sink
            .exported
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.quantity)
            .sum();
        assert_eq!(
            total_billed, 22,
            "total billed must equal exact recorded usage (10 + 5 + 7) with zero double-billing or lost increments"
        );
        assert_eq!(meter_a.get_usage("tenant-1", "api_calls").await.unwrap(), 0);

        // Verify failed export leaves the staged batch pending so the next flush retries
        // without losing usage or double-decrementing.
        meter_a
            .record_usage("tenant-1", "api_calls", 4)
            .await
            .expect("record 4");
        sink.fail_next.store(true, Ordering::SeqCst);
        assert!(meter_a.flush(sink.as_ref()).await.is_err());
        let retried = meter_a
            .flush(sink.as_ref())
            .await
            .expect("retry flush after sink recovery");
        assert_eq!(retried, 1);
        let total_after_retry: u64 = sink
            .exported
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.quantity)
            .sum();
        assert_eq!(total_after_retry, 26);
        assert_eq!(meter_a.flush(sink.as_ref()).await.unwrap(), 0);

        backend.close().await;
    }

    #[tokio::test]
    async fn slow_billing_sink_does_not_block_concurrent_record_usage() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        use rume_data::persistence::{DatabaseConfig, SqliteBackend};
        use tokio::sync::Notify;

        struct SlowSignalingSink {
            started: Arc<Notify>,
            release: Arc<Notify>,
            holding: Arc<AtomicBool>,
            exported: Mutex<Vec<UsageRecord>>,
        }

        impl BillingSink for SlowSignalingSink {
            fn export_batch<'a>(
                &'a self,
                records: &'a [UsageRecord],
            ) -> BoxFuture<'a, Result<(), MeteringError>> {
                let records = records.to_vec();
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                let holding = Arc::clone(&self.holding);
                Box::pin(async move {
                    started.notify_one();
                    // Hold the RPC open until the test releases it, so a
                    // blocking `record_usage` cannot quietly finish in time.
                    while holding.load(Ordering::SeqCst) {
                        release.notified().await;
                    }
                    self.exported.lock().unwrap().extend(records);
                    Ok(())
                })
            }
        }

        let db_dir = tempfile::TempDir::new().expect("temp dir");
        let db_path = db_dir.path().join("metering.sqlite");
        let cfg = DatabaseConfig::new(db_path.to_string_lossy().as_ref()).with_max_connections(4);
        let backend = Arc::new(SqliteBackend::new(&cfg).await.expect("open sqlite"));

        let meter = SqlUsageMeter::from_migrated(Arc::clone(&backend))
            .await
            .expect("ensure_schema");
        meter.record_usage("t1", "api", 5).await.expect("seed 5");

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let holding = Arc::new(AtomicBool::new(true));
        let sink = Arc::new(SlowSignalingSink {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            holding: Arc::clone(&holding),
            exported: Mutex::new(Vec::new()),
        });

        let flush_meter = meter.clone();
        let flush_sink = Arc::clone(&sink);
        let flush_task = tokio::spawn(async move { flush_meter.flush(flush_sink.as_ref()).await });

        // Wait until `flush` is actively awaiting the BillingSink RPC.
        started.notified().await;

        // `record_usage` must complete while `flush` is still held open. The
        // timeout keeps a regression from hanging the suite, and the sink is
        // only released afterwards, so a blocking implementation times out.
        tokio::time::timeout(Duration::from_secs(5), meter.record_usage("t1", "api", 1))
            .await
            .expect("record_usage must not block on the billing sink")
            .expect("record_usage during slow flush");

        holding.store(false, Ordering::SeqCst);
        release.notify_one();
        flush_task.await.unwrap().expect("slow flush completes");
        // Final flush exports the concurrent +1.
        meter.flush(sink.as_ref()).await.expect("drain +1");
        let total: u64 = sink
            .exported
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.quantity)
            .sum();
        assert_eq!(total, 6);

        backend.close().await;
    }

    #[tokio::test]
    async fn stale_claim_token_cannot_release_reclaimed_usage_batch() {
        use rume_data::persistence::{DatabaseConfig, SqliteBackend};

        let backend = Arc::new(
            SqliteBackend::new(&DatabaseConfig::new(":memory:"))
                .await
                .expect("open sqlite memory"),
        );
        let _meter = SqlUsageMeter::from_migrated(Arc::clone(&backend))
            .await
            .expect("ensure_schema");

        // Worker A inserts a staged batch with `tok-a`.
        backend
            .execute_params(
                sql::SQLITE_USAGE_METERING_BATCH_INSERT,
                &[
                    DbValue::from("batch-1"),
                    DbValue::from("[]"),
                    DbValue::from("tok-a"),
                    DbValue::from(60_000_i64),
                ],
            )
            .await
            .expect("insert batch");

        // Worker B reclaims the batch with `tok-b`.
        backend
            .execute_params(
                sql::SQLITE_USAGE_METERING_BATCH_CLAIM,
                &[
                    DbValue::from("tok-b"),
                    DbValue::from(60_000_i64),
                    DbValue::from("batch-1"),
                ],
            )
            .await
            .expect("reclaim batch");

        // Stale Worker A attempts to release with `tok-a` -> 0 rows affected, claim stays owned by `tok-b`.
        let affected_stale = backend
            .execute_params(
                sql::SQLITE_USAGE_METERING_BATCH_RELEASE_CLAIM,
                &[DbValue::from("batch-1"), DbValue::from("tok-a")],
            )
            .await
            .expect("stale release");
        assert_eq!(
            affected_stale, 0,
            "stale claim_token must not clear another worker's active claim"
        );

        // Active Worker B releases with `tok-b` -> 1 row affected.
        let affected_active = backend
            .execute_params(
                sql::SQLITE_USAGE_METERING_BATCH_RELEASE_CLAIM,
                &[DbValue::from("batch-1"), DbValue::from("tok-b")],
            )
            .await
            .expect("active release");
        assert_eq!(affected_active, 1);
    }
}
