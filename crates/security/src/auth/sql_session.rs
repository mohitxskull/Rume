//! SQL-backed [`SessionStore`] implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::sql;
use rume_data::persistence::{DatabaseBackend, DatabaseTransaction, DbRow, DbValue, DialectAssets};
use rume_foundation::time::{Clock, SystemClock};

use crate::auth::error::AuthError;
use crate::auth::session::{BoxFuture, Session, SessionStore, hash_session_id};
/// Every SQL statement of the session store, one set per dialect.
#[derive(Clone, Copy)]
struct SessionSql {
    prune_expired: &'static str,
    load: &'static str,
    upsert: &'static str,
    delete: &'static str,
    delete_user: &'static str,
}

static SESSION_SQL: DialectAssets<SessionSql> = DialectAssets::new(
    SessionSql {
        prune_expired: sql::PG_AUTH_SESSION_PRUNE_EXPIRED,
        load: sql::PG_AUTH_SESSION_LOAD,
        upsert: sql::PG_AUTH_SESSION_UPSERT,
        delete: sql::PG_AUTH_SESSION_DELETE,
        delete_user: sql::PG_AUTH_SESSION_DELETE_USER,
    },
    SessionSql {
        prune_expired: sql::MYSQL_AUTH_SESSION_PRUNE_EXPIRED,
        load: sql::MYSQL_AUTH_SESSION_LOAD,
        upsert: sql::MYSQL_AUTH_SESSION_UPSERT,
        delete: sql::MYSQL_AUTH_SESSION_DELETE,
        delete_user: sql::MYSQL_AUTH_SESSION_DELETE_USER,
    },
    SessionSql {
        prune_expired: sql::SQLITE_AUTH_SESSION_PRUNE_EXPIRED,
        load: sql::SQLITE_AUTH_SESSION_LOAD,
        upsert: sql::SQLITE_AUTH_SESSION_UPSERT,
        delete: sql::SQLITE_AUTH_SESSION_DELETE,
        delete_user: sql::SQLITE_AUTH_SESSION_DELETE_USER,
    },
);

fn decode_session_row(row: &DbRow) -> Result<Session, AuthError> {
    let map_err =
        |e: rume_data::persistence::PersistenceError| AuthError::ProviderError(e.to_string());
    let roles_json: String = row.get("roles_json").map_err(map_err)?;
    let permissions_json: String = row.get("permissions_json").map_err(map_err)?;
    let data_json: String = row.get("data_json").map_err(map_err)?;

    let roles: Vec<String> = serde_json::from_str(&roles_json)
        .map_err(|e| AuthError::ProviderError(format!("invalid roles_json: {e}")))?;
    let permissions: Vec<String> = serde_json::from_str(&permissions_json)
        .map_err(|e| AuthError::ProviderError(format!("invalid permissions_json: {e}")))?;
    let data: BTreeMap<String, String> = serde_json::from_str(&data_json)
        .map_err(|e| AuthError::ProviderError(format!("invalid data_json: {e}")))?;

    Ok(Session {
        id: row.get("id").map_err(map_err)?,
        user_id: row.get("user_id").map_err(map_err)?,
        tenant_id: row.get_opt("tenant_id").map_err(map_err)?,
        roles,
        permissions,
        expires_at: row.get("expires_at").map_err(map_err)?,
        absolute_expires_at: row.get_opt("absolute_expires_at").map_err(map_err)?,
        data,
    })
}

fn upsert_params(session: &Session, created_at: u64) -> Result<[DbValue; 9], AuthError> {
    let roles_json = serde_json::to_string(&session.roles)
        .map_err(|e| AuthError::ProviderError(e.to_string()))?;
    let permissions_json = serde_json::to_string(&session.permissions)
        .map_err(|e| AuthError::ProviderError(e.to_string()))?;
    let data_json = serde_json::to_string(&session.data)
        .map_err(|e| AuthError::ProviderError(e.to_string()))?;
    Ok([
        DbValue::from(hash_session_id(&session.id)),
        DbValue::from(session.user_id.as_str()),
        DbValue::from(session.tenant_id.as_deref()),
        DbValue::from(roles_json),
        DbValue::from(permissions_json),
        DbValue::from(data_json),
        DbValue::from(session.expires_at),
        session
            .absolute_expires_at
            .map_or(DbValue::Null, DbValue::from),
        DbValue::from(created_at),
    ])
}

/// Persistent SQL [`SessionStore`] across SQLite, PostgreSQL, and MySQL.
#[derive(Debug, Clone)]
pub struct SqlSessionStore<B: DatabaseBackend> {
    backend: Arc<B>,
    clock: Arc<dyn Clock>,
}

impl<B: DatabaseBackend> SqlSessionStore<B> {
    /// Creates a new [`SqlSessionStore`] backed by `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            clock: Arc::new(SystemClock),
        }
    }

    /// Uses `clock` for session expiry and write timestamps.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Deletes all expired sessions as of `now_epoch_sec`, returning the number removed.
    pub async fn prune_expired(&self, now_epoch_sec: u64) -> Result<u64, AuthError> {
        let stmt = SESSION_SQL
            .for_dialect(self.backend.dialect())
            .prune_expired;
        self.backend
            .execute_params(stmt, &[DbValue::from(now_epoch_sec)])
            .await
            .map_err(|e| AuthError::ProviderError(e.to_string()))
    }
}

impl<B: DatabaseBackend> SessionStore for SqlSessionStore<B> {
    fn now_epoch_secs(&self) -> u64 {
        self.clock.now().timestamp().max(0) as u64
    }

    fn load(&self, id: &str) -> BoxFuture<'_, Result<Option<Session>, AuthError>> {
        let raw_id = id.to_owned();
        let id = hash_session_id(id);
        Box::pin(async move {
            let stmt = SESSION_SQL.for_dialect(self.backend.dialect()).load;
            let Some(row) = self
                .backend
                .fetch_optional(stmt, &[DbValue::from(id)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?
            else {
                return Ok(None);
            };
            let mut session = decode_session_row(&row)?;
            if session.is_expired(&*self.clock) {
                return Ok(None);
            }
            // The stored ID is a hash; callers only ever see the cookie value.
            session.id = raw_id;
            Ok(Some(session))
        })
    }

    fn save(&self, session: Session) -> BoxFuture<'_, Result<(), AuthError>> {
        Box::pin(async move {
            let params = upsert_params(&session, self.clock.now().timestamp().max(0) as u64)?;
            let stmt = SESSION_SQL.for_dialect(self.backend.dialect()).upsert;
            self.backend
                .execute_params(stmt, &params)
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(())
        })
    }

    fn destroy(&self, id: &str) -> BoxFuture<'_, Result<(), AuthError>> {
        let id = hash_session_id(id);
        Box::pin(async move {
            let stmt = SESSION_SQL.for_dialect(self.backend.dialect()).delete;
            self.backend
                .execute_params(stmt, &[DbValue::from(id)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(())
        })
    }

    fn destroy_all_for_user(&self, user_id: &str) -> BoxFuture<'_, Result<u64, AuthError>> {
        let user_id = user_id.to_owned();
        Box::pin(async move {
            let stmt = SESSION_SQL.for_dialect(self.backend.dialect()).delete_user;
            self.backend
                .execute_params(stmt, &[DbValue::from(user_id)])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))
        })
    }

    fn regenerate_id(&self, old_id: &str) -> BoxFuture<'_, Result<Session, AuthError>> {
        let old_id = hash_session_id(old_id);
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let tx = self
                .backend
                .begin_immediate_transaction()
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            let load_stmt = SESSION_SQL.for_dialect(dialect).load;
            let Some(row) = tx
                .fetch_optional(load_stmt, &[DbValue::from(old_id.as_str())])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?
            else {
                let _ = tx.rollback().await;
                return Err(AuthError::InvalidCredentials("session not found".into()));
            };

            let old_session = decode_session_row(&row)?;
            if old_session.is_expired(&*self.clock) {
                let _ = tx.rollback().await;
                return Err(AuthError::InvalidCredentials("session expired".into()));
            }

            let delete_stmt = SESSION_SQL.for_dialect(dialect).delete;
            let affected = tx
                .execute_params(delete_stmt, &[DbValue::from(old_id.as_str())])
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            if affected != 1 {
                let _ = tx.rollback().await;
                return Err(AuthError::InvalidCredentials(
                    "session concurrently invalidated".into(),
                ));
            }

            let new_session = Session {
                id: crate::auth::session::random_b64_token(32),
                ..old_session
            };
            let params = upsert_params(&new_session, self.clock.now().timestamp().max(0) as u64)?;
            let upsert_stmt = SESSION_SQL.for_dialect(dialect).upsert;
            tx.execute_params(upsert_stmt, &params)
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;

            tx.commit()
                .await
                .map_err(|e| AuthError::ProviderError(e.to_string()))?;
            Ok(new_session)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume_data::persistence::{Migrator, SqliteBackend};

    fn now_secs() -> u64 {
        rume_foundation::time::now().timestamp().max(0) as u64
    }

    async fn setup_sqlite() -> Arc<SqliteBackend> {
        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        let migrator =
            Migrator::new().add_migrations(rume_data::persistence::migration::auth_migrations(
                rume_data::persistence::SqlDialect::Sqlite,
            ));
        migrator.run_pending(backend.as_ref()).await.unwrap();
        backend
    }

    #[tokio::test]
    async fn sql_session_store_save_load_destroy_and_prune_expired_on_sqlite() {
        let backend = setup_sqlite().await;
        let store = SqlSessionStore::new(backend);
        let now = now_secs();

        let active = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-active",
            "user-1",
            600,
        )
        .with_tenant_id("tenant-1")
        .with_role("admin")
        .with_permission("users:write")
        .with_data("theme", "dark");
        store.save(active.clone()).await.unwrap();

        let mut expired = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-expired",
            "user-2",
            0,
        );
        expired.expires_at = now.saturating_sub(10);
        store.save(expired).await.unwrap();

        let loaded = store.load("sess-active").await.unwrap().unwrap();
        assert_eq!(loaded, active);

        // Expired session returns None on load.
        assert!(store.load("sess-expired").await.unwrap().is_none());

        // Prune removes expired session and leaves active one.
        let pruned = store.prune_expired(now).await.unwrap();
        assert_eq!(pruned, 1);
        assert!(store.load("sess-active").await.unwrap().is_some());

        // Destroy removes active session.
        store.destroy("sess-active").await.unwrap();
        assert!(store.load("sess-active").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sql_session_store_hashes_ids_at_rest_and_revokes_all_for_user() {
        let backend = setup_sqlite().await;
        let store = SqlSessionStore::new(Arc::clone(&backend));

        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-plaintext-01",
                "user-9",
                600,
            ))
            .await
            .unwrap();

        let rows = backend
            .fetch_all("SELECT id FROM rume_sessions", &[])
            .await
            .unwrap();
        let stored: String = rows[0].get("id").unwrap();
        assert_eq!(stored, hash_session_id("sess-plaintext-01"));
        assert!(!stored.contains("sess-plaintext-01"));

        let loaded = store.load("sess-plaintext-01").await.unwrap().unwrap();
        assert_eq!(loaded.id, "sess-plaintext-01");

        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-plaintext-02",
                "user-9",
                600,
            ))
            .await
            .unwrap();
        store
            .save(Session::new(
                rume_foundation::time::system_now_epoch_secs(),
                "sess-plaintext-03",
                "user-10",
                600,
            ))
            .await
            .unwrap();

        assert_eq!(store.destroy_all_for_user("user-9").await.unwrap(), 2);
        assert!(store.load("sess-plaintext-01").await.unwrap().is_none());
        assert!(store.load("sess-plaintext-02").await.unwrap().is_none());
        assert!(store.load("sess-plaintext-03").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn sql_session_store_regenerate_id_rotates_atomically_and_rejects_expired_or_missing() {
        let backend = setup_sqlite().await;
        let store = SqlSessionStore::new(backend);
        let now = now_secs();

        // Missing session fails.
        assert!(matches!(
            store.regenerate_id("missing-id").await,
            Err(AuthError::InvalidCredentials(_))
        ));

        // Expired session fails.
        let mut expired = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-exp",
            "user-exp",
            0,
        );
        expired.expires_at = now.saturating_sub(5);
        store.save(expired).await.unwrap();
        assert!(matches!(
            store.regenerate_id("sess-exp").await,
            Err(AuthError::InvalidCredentials(_))
        ));

        // Active session rotates to a new ID, preserves payload, and invalidates old ID.
        let session = Session::new(
            rume_foundation::time::system_now_epoch_secs(),
            "sess-old",
            "user-42",
            600,
        )
        .with_tenant_id("tenant-a")
        .with_role("editor")
        .with_permission("docs:edit")
        .with_data("k", "v");
        store.save(session).await.unwrap();

        let rotated = store.regenerate_id("sess-old").await.unwrap();
        assert_ne!(rotated.id, "sess-old");
        assert_eq!(rotated.user_id, "user-42");
        assert_eq!(rotated.tenant_id.as_deref(), Some("tenant-a"));
        assert_eq!(rotated.roles, vec!["editor".to_string()]);
        assert_eq!(rotated.permissions, vec!["docs:edit".to_string()]);
        assert_eq!(rotated.data.get("k").map(String::as_str), Some("v"));

        assert!(store.load("sess-old").await.unwrap().is_none());
        assert_eq!(store.load(&rotated.id).await.unwrap().unwrap(), rotated);
    }
}
