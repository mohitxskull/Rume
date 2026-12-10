//! Transaction-scoped database backend for HTTP tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rume_data::persistence::backend::BoxFuture;
use rume_data::persistence::{
    DatabaseBackend, DatabasePool, DatabaseTransaction, DbRow, DbValue, PersistenceError,
};
use rume_foundation::sql::SqlDialect;

/// A [`DatabaseBackend`] pinned to one open outer transaction.
///
/// Every nested `begin_transaction` becomes a `SAVEPOINT`, so handler code that
/// commits or rolls back its own transaction cannot destroy the outer one;
/// dropping the fixture rolls the whole test back. The outer connection is
/// held for the fixture's lifetime, so the underlying pool must have at least
/// one connection and must not be used independently while it is alive.
pub struct RollbackTestPool<B: DatabaseBackend> {
    transaction: Arc<B::Transaction>,
    next_savepoint: AtomicU64,
    closed: Arc<AtomicBool>,
}

impl<B: DatabaseBackend> std::fmt::Debug for RollbackTestPool<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RollbackTestPool")
            .field("dialect", &self.dialect())
            .field("closed", &self.closed.load(Ordering::SeqCst))
            .finish()
    }
}

impl<B: DatabaseBackend> RollbackTestPool<B> {
    /// Pins a connection from `pool` and opens the outer transaction.
    pub async fn new(pool: &DatabasePool<B>) -> Result<Self, PersistenceError> {
        let transaction = pool.backend().begin_transaction().await?;
        Ok(Self {
            transaction: Arc::new(transaction),
            next_savepoint: AtomicU64::new(0),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Rolls the outer transaction back.
    pub async fn rollback(&self) -> Result<(), PersistenceError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.transaction.rollback().await
    }

    fn savepoint(&self) -> String {
        format!("sp_{}", self.next_savepoint.fetch_add(1, Ordering::SeqCst))
    }
}

impl<B: DatabaseBackend> Drop for RollbackTestPool<B> {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                "RollbackTestPool dropped without rollback; the outer transaction is discarded by the driver"
            );
        }
    }
}

impl<B: DatabaseBackend> DatabaseBackend for RollbackTestPool<B> {
    type Transaction = SavepointTransaction<B>;

    fn ping(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async { Ok(()) })
    }

    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        self.transaction.execute_params(statement, params)
    }

    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        self.transaction.query_scalar_params(query, params)
    }

    fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        self.transaction.fetch_all(statement, params)
    }

    fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        self.transaction.fetch_optional(statement, params)
    }

    fn begin_transaction(&self) -> BoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
        let name = self.savepoint();
        let outer = Arc::clone(&self.transaction);
        Box::pin(async move {
            outer.execute(&format!("SAVEPOINT {name}")).await?;
            Ok(SavepointTransaction {
                outer,
                savepoint: name,
                finished: Arc::new(AtomicBool::new(false)),
            })
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.rollback().await;
        })
    }

    fn dialect(&self) -> SqlDialect {
        self.transaction.dialect()
    }
}

/// A nested transaction implemented as a savepoint on [`RollbackTestPool`].
pub struct SavepointTransaction<B: DatabaseBackend> {
    outer: Arc<B::Transaction>,
    savepoint: String,
    finished: Arc<AtomicBool>,
}

impl<B: DatabaseBackend> Clone for SavepointTransaction<B> {
    fn clone(&self) -> Self {
        Self {
            outer: Arc::clone(&self.outer),
            savepoint: self.savepoint.clone(),
            finished: Arc::clone(&self.finished),
        }
    }
}

impl<B: DatabaseBackend> std::fmt::Debug for SavepointTransaction<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavepointTransaction")
            .field("savepoint", &self.savepoint)
            .finish()
    }
}

impl<B: DatabaseBackend> DatabaseTransaction for SavepointTransaction<B> {
    fn dialect(&self) -> SqlDialect {
        self.outer.dialect()
    }

    fn execute_params(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<u64, PersistenceError>> {
        self.outer.execute_params(statement, params)
    }

    fn query_scalar_params(
        &self,
        query: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<String>, PersistenceError>> {
        self.outer.query_scalar_params(query, params)
    }

    fn fetch_all(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        self.outer.fetch_all(statement, params)
    }

    fn fetch_optional(
        &self,
        statement: &str,
        params: &[DbValue],
    ) -> BoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
        self.outer.fetch_optional(statement, params)
    }

    fn commit(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async move {
            if self.finished.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            self.outer
                .execute(&format!("RELEASE SAVEPOINT {}", self.savepoint))
                .await?;
            Ok(())
        })
    }

    fn rollback(&self) -> BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async move {
            if self.finished.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            self.outer
                .execute(&format!("ROLLBACK TO SAVEPOINT {}", self.savepoint))
                .await?;
            self.outer
                .execute(&format!("RELEASE SAVEPOINT {}", self.savepoint))
                .await?;
            Ok(())
        })
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use rume_data::persistence::{DatabaseConfig, SqliteBackend};

    async fn pool() -> DatabasePool<SqliteBackend> {
        let backend = SqliteBackend::in_memory().await.expect("sqlite");
        DatabasePool::new(backend, DatabaseConfig::new("sqlite::memory:"))
    }

    #[tokio::test]
    async fn nested_commits_and_rollbacks_stay_inside_the_outer_transaction() {
        let pool = pool().await;
        pool.backend()
            .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .await
            .expect("create");
        let rollback = RollbackTestPool::new(&pool).await.expect("rollback pool");

        rollback
            .execute("INSERT INTO t (name) VALUES ('outer')")
            .await
            .expect("outer insert");
        let tx = rollback.begin_transaction().await.expect("savepoint");
        tx.execute("INSERT INTO t (name) VALUES ('committed')")
            .await
            .expect("insert");
        tx.commit().await.expect("release");

        let tx = rollback.begin_transaction().await.expect("savepoint");
        tx.execute("INSERT INTO t (name) VALUES ('rolled back')")
            .await
            .expect("insert");
        tx.rollback().await.expect("rollback savepoint");

        let rows = rollback
            .fetch_all("SELECT name FROM t ORDER BY id", &[])
            .await
            .expect("rows");
        assert_eq!(rows.len(), 2);

        rollback.rollback().await.expect("outer rollback");
        let rows = pool
            .backend()
            .fetch_all("SELECT name FROM t", &[])
            .await
            .expect("rows");
        assert!(rows.is_empty(), "outer rollback must discard every write");
    }
}
