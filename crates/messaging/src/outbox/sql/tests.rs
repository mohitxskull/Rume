use super::*;

#[test]
fn postgres_and_mysql_outbox_fetch_pending_sql_omits_for_update_skip_locked() {
    for dialect in [SqlDialect::Postgres, SqlDialect::MySql] {
        let sql = OutboxSql::for_dialect(dialect);
        let fetch_upper = sql.fetch_pending.to_ascii_uppercase();
        let claim_upper = sql.claim.to_ascii_uppercase();

        assert!(
            !fetch_upper.contains("FOR UPDATE"),
            "fetch-pending SQL must omit FOR UPDATE for {dialect:?}: {}",
            sql.fetch_pending
        );
        assert!(
            !fetch_upper.contains("SKIP LOCKED"),
            "fetch-pending SQL must omit SKIP LOCKED for {dialect:?}: {}",
            sql.fetch_pending
        );
        assert!(
            claim_upper.contains("FOR UPDATE SKIP LOCKED"),
            "claim SQL must retain FOR UPDATE SKIP LOCKED for {dialect:?}: {}",
            sql.claim
        );
    }
}

#[cfg(feature = "sqlite")]
mod sqlite_outbox_tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Arc;

    use rume_data::persistence::{DatabaseConfig, SqliteBackend};
    use tokio::sync::Barrier;
    use uuid::Uuid;

    use crate::outbox::{OutboxError, OutboxMessage, OutboxRepository, OutboxStatus};

    struct TempSqliteDir {
        path: PathBuf,
    }

    impl TempSqliteDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("rume-sqlite-outbox-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp sqlite dir");
            Self { path }
        }
    }

    impl Drop for TempSqliteDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_concurrent_outbox_claims_with_immediate_tx_never_hit_busy_or_duplicate() {
        let temp_dir = TempSqliteDir::new();
        let db_path = temp_dir.path.join("outbox.db");
        let config = DatabaseConfig::new(db_path.display().to_string()).with_max_connections(8);
        let backend = Arc::new(
            SqliteBackend::new(&config)
                .await
                .expect("open multi-connection sqlite backend"),
        );
        backend
            .init_outbox_table()
            .await
            .expect("init outbox table");

        const TOTAL_MESSAGES: usize = 40;
        const WORKER_COUNT: usize = 8;

        for i in 0..TOTAL_MESSAGES {
            let msg = OutboxMessage::new(
                format!("msg-{i:03}"),
                "order.created",
                format!(r#"{{"seq":{i}}}"#).into_bytes(),
            );
            backend.save(msg).await.expect("save outbox message");
        }

        let barrier = Arc::new(Barrier::new(WORKER_COUNT));
        let mut handles = Vec::with_capacity(WORKER_COUNT);
        for _ in 0..WORKER_COUNT {
            let backend = Arc::clone(&backend);
            let barrier = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let mut claimed_ids = Vec::new();
                loop {
                    let batch = backend.claim_pending_with_lease(2, 30).await?;
                    if batch.is_empty() {
                        break;
                    }
                    for msg in batch {
                        assert_eq!(msg.status, OutboxStatus::InFlight);
                        assert!(msg.lease_token.is_some());
                        assert!(msg.lease_expires_at.is_some());
                        claimed_ids.push(msg.id);
                    }
                }
                Ok::<Vec<String>, OutboxError>(claimed_ids)
            }));
        }

        let mut all_claimed = Vec::with_capacity(TOTAL_MESSAGES);
        let mut errors = Vec::new();
        for handle in handles {
            match handle.await.expect("worker task must not panic") {
                Ok(ids) => all_claimed.extend(ids),
                Err(err) => errors.push(err.to_string()),
            }
        }

        assert!(
            errors.is_empty(),
            "concurrent claims must not hit SQLITE_BUSY or RowNotFound, got: {errors:?}"
        );
        assert_eq!(
            all_claimed.len(),
            TOTAL_MESSAGES,
            "all seeded messages must be claimed across workers"
        );
        let unique: HashSet<String> = all_claimed.into_iter().collect();
        assert_eq!(
            unique.len(),
            TOTAL_MESSAGES,
            "claimed message IDs must be strictly disjoint across workers"
        );
        assert!(
            backend
                .fetch_pending(TOTAL_MESSAGES)
                .await
                .expect("fetch_pending")
                .is_empty(),
            "no messages should remain in pending status after all are claimed"
        );
        // `pending_count` includes both `'pending'` and `'inflight'` rows until published.
        assert_eq!(
            backend.pending_count().await.expect("pending_count"),
            TOTAL_MESSAGES
        );
    }

    #[tokio::test]
    async fn sqlite_outbox_recover_expired_increments_retry_count_and_fails_at_max_retries() {
        let backend = SqliteBackend::in_memory().await.expect("sqlite in-memory");
        backend
            .init_outbox_table()
            .await
            .expect("init outbox table");

        let msg = OutboxMessage::new(
            "poison-outbox-1",
            "order.poison",
            br#"{"poison":true}"#.to_vec(),
        );
        backend.save(msg).await.expect("save poison message");

        // 1st claim with 0s lease -> expires immediately, recovery increments retry_count to 1 (< 2 => pending).
        let claimed1 = backend
            .claim_pending_with_lease(1, 0)
            .await
            .expect("first claim");
        assert_eq!(claimed1.len(), 1);
        assert_eq!(claimed1[0].retry_count, 0);

        let recovered1 = backend
            .recover_expired_claims_with_max_retries(0, 2)
            .await
            .expect("first recovery");
        assert_eq!(recovered1, 1);
        assert_eq!(backend.failed_count().await.expect("failed_count"), 0);
        assert_eq!(backend.pending_count().await.expect("pending_count"), 1);

        // 2nd claim with 0s lease -> sees retry_count == 1; recovery increments to 2 (>= 2 => failed).
        let claimed2 = backend
            .claim_pending_with_lease(1, 0)
            .await
            .expect("second claim");
        assert_eq!(claimed2.len(), 1);
        assert_eq!(claimed2[0].retry_count, 1);

        let recovered2 = backend
            .recover_expired_claims_with_max_retries(0, 2)
            .await
            .expect("second recovery");
        assert_eq!(recovered2, 1);
        assert_eq!(backend.pending_count().await.expect("pending_count"), 0);
        assert_eq!(backend.failed_count().await.expect("failed_count"), 1);

        let failed = backend.fetch_failed(10).await.expect("fetch_failed");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id, "poison-outbox-1");
        assert_eq!(failed[0].status, OutboxStatus::Failed);
        assert_eq!(failed[0].retry_count, 2);
    }
}

mod statement_counting {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use rume_data::persistence::backend::{
        BoxFuture as DataBoxFuture, DatabaseBackend, DatabaseTransaction, DbValue,
    };
    use rume_data::persistence::{DbRow, PersistenceError};

    use crate::outbox::OutboxRepository;

    use super::*;

    /// Backend that records every driver call and synthesizes claim rows.
    #[derive(Debug, Clone)]
    struct CountingBackend {
        dialect: SqlDialect,
        claim_rows: usize,
        statements: Arc<AtomicUsize>,
        int_params: Arc<Mutex<Vec<i64>>>,
    }

    impl CountingBackend {
        fn new(dialect: SqlDialect, claim_rows: usize) -> Self {
            Self {
                dialect,
                claim_rows,
                statements: Arc::new(AtomicUsize::new(0)),
                int_params: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn statement_count(&self) -> usize {
            self.statements.load(Ordering::SeqCst)
        }

        fn recorded_int_params(&self) -> Vec<i64> {
            self.int_params.lock().expect("int params").clone()
        }

        fn record(&self, params: &[DbValue]) {
            self.statements.fetch_add(1, Ordering::SeqCst);
            let mut ints = self.int_params.lock().expect("int params");
            for param in params {
                if let DbValue::Int(value) = param {
                    ints.push(*value);
                }
            }
        }

        fn outbox_row(index: usize) -> DbRow {
            let columns = [
                "id",
                "event_type",
                "payload",
                "status",
                "retry_count",
                "created_at",
                "last_error",
                "next_retry_at",
                "lease_token",
                "lease_expires_at",
                "trace_context",
            ];
            DbRow::new(
                columns.iter().map(|column| column.to_string()).collect(),
                vec![
                    DbValue::Text(format!("msg-{index}")),
                    DbValue::Text("event.test".into()),
                    DbValue::Bytes(Vec::new()),
                    DbValue::Text("pending".into()),
                    DbValue::Int(0),
                    DbValue::Int(0),
                    DbValue::Null,
                    DbValue::Null,
                    DbValue::Null,
                    DbValue::Null,
                    DbValue::Null,
                ],
            )
        }

        fn lease_row(value: i64) -> DbRow {
            DbRow::new(
                vec!["lease_expires_at".to_string()],
                vec![DbValue::Int(value)],
            )
        }
    }

    impl DatabaseBackend for CountingBackend {
        type Transaction = CountingTransaction;

        fn ping(&self) -> DataBoxFuture<'_, Result<(), PersistenceError>> {
            Box::pin(async { Ok(()) })
        }

        fn execute_params(
            &self,
            _statement: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<u64, PersistenceError>> {
            self.record(params);
            Box::pin(async { Ok(1) })
        }

        fn query_scalar_params(
            &self,
            _query: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<Option<String>, PersistenceError>> {
            self.record(params);
            Box::pin(async { Ok(Some("0".into())) })
        }

        fn fetch_all(
            &self,
            statement: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
            self.record(params);
            let rows: Vec<DbRow> = if statement.contains("(VALUES") {
                (0..self.claim_rows)
                    .map(|index| {
                        DbRow::new(
                            vec!["id".to_string(), "lease_expires_at".to_string()],
                            vec![
                                DbValue::Text(format!("msg-{index}")),
                                DbValue::Int(1_000 + index as i64),
                            ],
                        )
                    })
                    .collect()
            } else {
                (0..self.claim_rows).map(Self::outbox_row).collect()
            };
            Box::pin(async move { Ok(rows) })
        }

        fn fetch_optional(
            &self,
            statement: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
            self.record(params);
            let row = if statement.contains("RETURNING lease_expires_at")
                || statement.starts_with("SELECT lease_expires_at")
            {
                Some(Self::lease_row(1_234))
            } else if statement.contains("FOR UPDATE SKIP LOCKED") {
                Some(Self::outbox_row(0))
            } else {
                None
            };
            Box::pin(async move { Ok(row) })
        }

        fn begin_transaction(
            &self,
        ) -> DataBoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
            self.statements.fetch_add(1, Ordering::SeqCst);
            let backend = self.clone();
            Box::pin(async move { Ok(CountingTransaction { backend }) })
        }

        fn dialect(&self) -> SqlDialect {
            self.dialect
        }
    }

    #[derive(Debug, Clone)]
    struct CountingTransaction {
        backend: CountingBackend,
    }

    impl DatabaseTransaction for CountingTransaction {
        fn dialect(&self) -> SqlDialect {
            self.backend.dialect
        }

        fn execute_params(
            &self,
            statement: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<u64, PersistenceError>> {
            self.backend.execute_params(statement, params)
        }

        fn query_scalar_params(
            &self,
            query: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<Option<String>, PersistenceError>> {
            self.backend.query_scalar_params(query, params)
        }

        fn fetch_all(
            &self,
            statement: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
            self.backend.fetch_all(statement, params)
        }

        fn fetch_optional(
            &self,
            statement: &str,
            params: &[DbValue],
        ) -> DataBoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
            self.backend.fetch_optional(statement, params)
        }

        fn commit(&self) -> DataBoxFuture<'_, Result<(), PersistenceError>> {
            self.backend.statements.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }

        fn rollback(&self) -> DataBoxFuture<'_, Result<(), PersistenceError>> {
            self.backend.statements.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn postgres_outbox_claim_uses_o1_statements_for_any_batch_size() {
        for limit in [1usize, 2, 10, 50, 100] {
            let backend = CountingBackend::new(SqlDialect::Postgres, limit);
            let repository = SqlOutboxRepository::new(backend.clone());

            let claimed = repository
                .claim_pending_with_lease(limit, 30)
                .await
                .expect("claim");

            assert_eq!(claimed.len(), limit, "every claimed row must be returned");
            assert!(
                claimed.iter().all(|msg| msg.lease_expires_at.is_some()),
                "batched lease update must populate every expiry"
            );
            // begin + claim SELECT + one batched lease UPDATE + commit
            assert_eq!(
                backend.statement_count(),
                4,
                "limit {limit} must execute a constant number of statements"
            );
        }
    }

    #[tokio::test]
    async fn claim_clamps_oversized_lease_on_every_dialect() {
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql, SqlDialect::Sqlite] {
            let backend = CountingBackend::new(dialect, 1);
            let repository = SqlOutboxRepository::new(backend.clone());

            let claimed = repository
                .claim_pending_with_lease(1, u64::MAX)
                .await
                .expect("oversized lease must not overflow");

            assert_eq!(claimed.len(), 1, "{dialect:?}");
            assert!(
                backend
                    .recorded_int_params()
                    .contains(&super::repository::MAX_OUTBOX_LEASE_MS),
                "{dialect:?} must clamp the lease to MAX_OUTBOX_LEASE_MS"
            );
            assert!(
                backend
                    .recorded_int_params()
                    .iter()
                    .all(|value| *value >= 0),
                "{dialect:?} must never bind a negative lease"
            );
        }
    }

    #[tokio::test]
    async fn purge_published_clamps_oversized_age_on_every_dialect() {
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql, SqlDialect::Sqlite] {
            let backend = CountingBackend::new(dialect, 0);
            let repository = SqlOutboxRepository::new(backend.clone());

            repository
                .purge_published(u64::MAX, usize::MAX)
                .await
                .expect("oversized purge must not overflow");

            let params = backend.recorded_int_params();
            assert!(
                params.iter().all(|value| *value >= 0),
                "{dialect:?} must never bind a negative age or limit: {params:?}"
            );
            assert!(
                params.contains(&i64::MAX),
                "{dialect:?} must clamp to i64::MAX: {params:?}"
            );
        }
    }
}
