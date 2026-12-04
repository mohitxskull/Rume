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
