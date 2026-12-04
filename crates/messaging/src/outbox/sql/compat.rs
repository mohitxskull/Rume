//! Forwarding shims keeping the historical `OutboxRepository` /
//! `TransactionalOutbox` implementations on the concrete `rume_data` backends.
//!
//! Each method delegates to [`SqlOutboxRepository`], so there is exactly one
//! real implementation while `PostgresBackend`, `MysqlBackend`, and
//! `SqliteBackend` keep the public API callers already use.

use crate::outbox::error::OutboxError;
use crate::outbox::message::OutboxMessage;
use crate::outbox::repository::{BoxFuture, OutboxRepository, TransactionalOutbox};

use super::SqlOutboxRepository;

macro_rules! forward_outbox_repository {
    ($backend:ty, $transaction:ty) => {
        impl OutboxRepository for $backend {
            fn save(&self, msg: OutboxMessage) -> BoxFuture<'_, Result<(), OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.save(msg).await })
            }

            fn fetch_pending(
                &self,
                limit: usize,
            ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.fetch_pending(limit).await })
            }

            fn claim_pending_with_lease(
                &self,
                limit: usize,
                lease_duration_secs: u64,
            ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move {
                    repo.claim_pending_with_lease(limit, lease_duration_secs)
                        .await
                })
            }

            fn renew_outbox_lease(
                &self,
                id: &str,
                lease_token: &str,
                extension_secs: u64,
            ) -> BoxFuture<'_, Result<(), OutboxError>> {
                let id = id.to_string();
                let lease_token = lease_token.to_string();
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move {
                    repo.renew_outbox_lease(&id, &lease_token, extension_secs)
                        .await
                })
            }

            fn mark_published(
                &self,
                id: &str,
                lease_token: &str,
            ) -> BoxFuture<'_, Result<(), OutboxError>> {
                let id = id.to_string();
                let lease_token = lease_token.to_string();
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.mark_published(&id, &lease_token).await })
            }

            fn mark_failed_with_max_retries(
                &self,
                id: &str,
                lease_token: &str,
                error: String,
                max_retries: u32,
            ) -> BoxFuture<'_, Result<(), OutboxError>> {
                let id = id.to_string();
                let lease_token = lease_token.to_string();
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move {
                    repo.mark_failed_with_max_retries(&id, &lease_token, error, max_retries)
                        .await
                })
            }

            fn recover_expired_claims(
                &self,
                max_lease_age_secs: u64,
            ) -> BoxFuture<'_, Result<usize, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.recover_expired_claims(max_lease_age_secs).await })
            }

            fn recover_expired_claims_with_max_retries(
                &self,
                max_lease_age_secs: u64,
                max_retries: u32,
            ) -> BoxFuture<'_, Result<usize, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move {
                    repo.recover_expired_claims_with_max_retries(max_lease_age_secs, max_retries)
                        .await
                })
            }

            fn pending_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.pending_count().await })
            }

            fn published_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.published_count().await })
            }

            fn failed_count(&self) -> BoxFuture<'_, Result<usize, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.failed_count().await })
            }

            fn fetch_failed(
                &self,
                limit: usize,
            ) -> BoxFuture<'_, Result<Vec<OutboxMessage>, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.fetch_failed(limit).await })
            }

            fn reprocess_failed(&self, id: &str) -> BoxFuture<'_, Result<(), OutboxError>> {
                let id = id.to_string();
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.reprocess_failed(&id).await })
            }

            fn purge_published(
                &self,
                older_than_secs: u64,
                limit: usize,
            ) -> BoxFuture<'_, Result<usize, OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.purge_published(older_than_secs, limit).await })
            }
        }

        impl TransactionalOutbox<$transaction> for $backend {
            fn save_tx<'a>(
                &'a self,
                tx: &'a $transaction,
                msg: OutboxMessage,
            ) -> BoxFuture<'a, Result<(), OutboxError>> {
                let repo = SqlOutboxRepository::new(self.clone());
                Box::pin(async move { repo.save_tx(tx, msg).await })
            }
        }
    };
}

#[cfg(feature = "postgres")]
forward_outbox_repository!(
    rume_data::persistence::PostgresBackend,
    rume_data::persistence::PostgresTransaction
);

#[cfg(feature = "mysql")]
forward_outbox_repository!(
    rume_data::persistence::MysqlBackend,
    rume_data::persistence::MysqlTransaction
);

#[cfg(feature = "sqlite")]
forward_outbox_repository!(
    rume_data::persistence::SqliteBackend,
    rume_data::persistence::SqliteTransaction
);
