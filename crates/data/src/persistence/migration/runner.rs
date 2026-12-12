//! Migration registry and execution runner: the [`Migrator`] type plus the run/rollback
//! loops over the dialect-specific backends and the MySQL session-locking helpers.

use std::sync::Arc;

#[cfg(feature = "mysql")]
use super::preflight::{
    COMMIT_SQL, MYSQL_CLOCK, MYSQL_MIGRATION_LOCK, MYSQL_MIGRATION_UNLOCK, MYSQL_START_TRANSACTION,
    ROLLBACK_SQL, ensure_applied_order_column_mysql, fetch_applied_order_rows_mysql,
    next_applied_order_mysql,
};
use super::preflight::{
    LIST_APPLIED_MIGRATIONS_SQL, PG_ADVISORY_LOCK, PG_CLOCK, SQLITE_BUSY_TIMEOUT, SQLITE_CLOCK,
    audit_migrations, core_migrations, delete_migration_query, ensure_applied_order_column_backend,
    ensure_applied_order_column_tx, fetch_applied_order_rows_tx, find_checksum_query,
    insert_migration_query, migration_ledger_exists_query, migrations_schema_ddl,
    next_applied_order_tx, parse_clock_or_now, select_rollback_target,
};
use crate::persistence::backend::{DatabaseBackend, DatabaseTransaction, DbValue};
use crate::persistence::builder::SqlDialect;
use crate::persistence::error::PersistenceError;

/// Canonical migration identifier for Rume core persistence schemas.
pub const RUME_CORE_MIGRATION_ID: &str = "20261104_001_rume_core_schemas";

/// Canonical migration identifier for the Rume audit log schema.
pub const RUME_AUDIT_MIGRATION_ID: &str = "20261104_002_rume_audit_schema";

/// Canonical migration identifier for the Rume auth and multi-tenancy schemas.
pub const RUME_AUTH_MIGRATION_ID: &str = "20261126_001_rume_auth_schemas";

/// Canonical migration identifier for the session absolute-expiry column.
pub const RUME_AUTH_SESSION_ABSOLUTE_EXPIRY_MIGRATION_ID: &str =
    "20261206_001_rume_auth_session_absolute_expiry";

/// A single versioned database migration step.
#[derive(Clone)]
pub struct Migration {
    /// Unique identifier for this migration (e.g., "20261102_001_create_users").
    pub id: String,
    /// Human-readable description of changes in this migration.
    pub description: String,
    /// Up statement to execute.
    pub up_sql: Option<String>,
    /// Down statement to execute on rollback.
    pub down_sql: Option<String>,
    /// Whether the up statement must run outside a transaction (PostgreSQL only).
    ///
    /// Why: statements such as `CREATE INDEX CONCURRENTLY` cannot run inside a transaction
    /// block. On other dialects the migration still runs in the normal transactional path.
    pub non_transactional: bool,
}

impl std::fmt::Debug for Migration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Migration")
            .field("id", &self.id)
            .field("description", &self.description)
            .field("up_sql", &self.up_sql)
            .field("down_sql", &self.down_sql)
            .field("non_transactional", &self.non_transactional)
            .finish()
    }
}

impl Migration {
    /// Creates a new migration with an up statement.
    pub fn from_sql(
        id: impl Into<String>,
        description: impl Into<String>,
        up_sql: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            up_sql: Some(up_sql.into()),
            down_sql: None,
            non_transactional: false,
        }
    }

    /// Attaches a down statement for rollback support.
    pub fn with_down(mut self, down_sql: impl Into<String>) -> Self {
        self.down_sql = Some(down_sql.into());
        self
    }

    /// Marks the migration as requiring execution outside a transaction on PostgreSQL.
    ///
    /// Use this for statements such as `CREATE INDEX CONCURRENTLY` that PostgreSQL rejects
    /// inside a transaction block.
    pub fn non_transactional(mut self) -> Self {
        self.non_transactional = true;
        self
    }

    /// Computes the SHA-256 hexadecimal digest of the migration's `up_sql` statement.
    ///
    /// For no-SQL migrations (`up_sql == None`), returns a deterministic non-empty sentinel digest
    /// so ledger verification never mistakes an intentional no-SQL migration for a corrupt empty checksum.
    pub fn checksum(&self) -> String {
        use sha2::{Digest, Sha256};
        let bytes = match &self.up_sql {
            Some(s) => s.as_bytes(),
            None => b"__rume_no_sql_migration__",
        };
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }
}

/// Summary report of executed migrations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationSummary {
    /// Identifiers of applied migrations in order of execution.
    pub applied: Vec<String>,
}

/// Migration registry and execution runner.
#[derive(Debug, Clone)]
pub struct Migrator {
    migrations: Vec<Migration>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl Default for Migrator {
    fn default() -> Self {
        Self {
            migrations: Vec::new(),
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }
}

impl Migrator {
    /// Creates an empty migrator registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses `clock` for ledger timestamps when the database clock is unavailable.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Registers the Rume core persistence and audit log migrations appropriate for the given dialect.
    ///
    /// Kept as a convenience aggregator for callers that cannot yet register
    /// [`core_migrations`](super::preflight::core_migrations) and
    /// [`audit_migrations`](super::preflight::audit_migrations) explicitly; it
    /// contains no SQL of its own.
    pub fn with_rume_core(mut self, dialect: SqlDialect) -> Self {
        // Why: `20261104_001_rume_core_schemas` `up_sql` must stay byte-for-byte immutable so
        // already-deployed databases do not fail checksum verification with
        // `MigrationChecksumMismatch`; `rume_audit_log` is registered as append-only
        // `20261104_002_rume_audit_schema` instead of mutating `001`, and
        // `core_down.sql` never drops `rume_migrations` or `rume_audit_log` (revisit only on a
        // breaking major-version schema reset with an explicit ledger rewrite).
        let mut migrations = core_migrations(dialect);
        migrations.extend(audit_migrations(dialect));
        migrations.extend(self.migrations);
        Self::assert_unique_ids(&migrations);
        self.migrations = migrations;
        self
    }

    /// Registers a migration.
    ///
    /// # Panics
    ///
    /// Panics if a migration with the same ID is already registered: duplicate IDs make the
    /// applied-migration ledger ambiguous (one row could satisfy two definitions), so they
    /// are rejected at registration time rather than silently applied twice.
    pub fn add_migration(mut self, migration: Migration) -> Self {
        assert!(
            !self.migrations.iter().any(|m| m.id == migration.id),
            "duplicate migration id: {}",
            migration.id
        );
        self.migrations.push(migration);
        self
    }

    /// Registers every migration yielded by `migrations`.
    ///
    /// # Panics
    ///
    /// Panics if a migration ID is duplicated (see [`Self::add_migration`]).
    pub fn add_migrations(mut self, migrations: impl IntoIterator<Item = Migration>) -> Self {
        for migration in migrations {
            self = self.add_migration(migration);
        }
        self
    }

    fn assert_unique_ids(migrations: &[Migration]) {
        let mut seen = std::collections::HashSet::with_capacity(migrations.len());
        for migration in migrations {
            assert!(
                seen.insert(migration.id.as_str()),
                "duplicate migration id: {}",
                migration.id
            );
        }
    }

    /// Returns registered migrations.
    pub fn migrations(&self) -> &[Migration] {
        &self.migrations
    }

    /// Returns whether the migration ledger table already exists, without creating it.
    ///
    /// Why: inspection APIs (`pending_migrations`, `applied_migrations`,
    /// `verify_applied_checksums`) must be read-only: they can run against a replica or a
    /// least-privilege connection that has no DDL rights.
    async fn ledger_exists<B: DatabaseBackend>(backend: &B) -> Result<bool, PersistenceError> {
        let value = backend
            .query_scalar(migration_ledger_exists_query(backend.dialect()))
            .await?;
        Ok(match backend.dialect() {
            SqlDialect::Postgres => value.as_deref().is_some_and(|v| !v.is_empty()),
            SqlDialect::MySql | SqlDialect::Sqlite => value.as_deref().is_some_and(|v| v != "0"),
        })
    }

    /// Finds all registered migrations that have not yet been applied to the given database backend.
    pub async fn pending_migrations<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<Vec<String>, PersistenceError> {
        if !Self::ledger_exists(backend).await? {
            return Ok(self.migrations.iter().map(|m| m.id.clone()).collect());
        }

        let check_sql = find_checksum_query(backend.dialect());
        let mut pending = Vec::new();
        for migration in &self.migrations {
            let id_param = [DbValue::from(migration.id.as_str())];
            let stored_checksum = backend.query_scalar_params(check_sql, &id_param).await?;
            if let Some(actual) = stored_checksum {
                let expected = migration.checksum();
                if actual.is_empty() || actual != expected {
                    return Err(PersistenceError::MigrationChecksumMismatch {
                        migration: migration.id.clone(),
                        expected,
                        actual,
                    });
                }
            } else {
                pending.push(migration.id.clone());
            }
        }
        Ok(pending)
    }

    /// Returns the list of applied migration IDs and timestamps from the database.
    pub async fn applied_migrations<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<Vec<(String, i64)>, PersistenceError> {
        if !Self::ledger_exists(backend).await? {
            return Ok(Vec::new());
        }
        let rows = backend.fetch_all(LIST_APPLIED_MIGRATIONS_SQL, &[]).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.get("id")?;
            let applied_at: i64 = row.get("applied_at")?;
            out.push((id, applied_at));
        }
        Ok(out)
    }

    /// Executes all unapplied pending migrations in order on any [`DatabaseBackend`].
    pub async fn run_pending<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<MigrationSummary, PersistenceError> {
        self.run_pending_backend(backend).await
    }

    /// Rolls back the most recently applied migration on any [`DatabaseBackend`].
    ///
    /// Fails closed with [`PersistenceError::IrreversibleMigration`] if the target
    /// migration lacks a `down_sql` rollback script, preserving executed state.
    pub async fn rollback_last<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<Option<String>, PersistenceError> {
        self.rollback_last_backend(backend).await
    }

    /// Preflight verification on any [`DatabaseBackend`]: fails closed if any registered migrations have not been applied.
    pub async fn verify_no_pending<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<(), PersistenceError> {
        self.verify_no_pending_backend(backend).await
    }

    /// Verifies checksums of all applied migrations against local definitions on any [`DatabaseBackend`].
    ///
    /// Fails closed with [`PersistenceError::MigrationChecksumMismatch`] if any applied migration has drifted.
    pub async fn verify_applied_checksums<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<(), PersistenceError> {
        if !Self::ledger_exists(backend).await? {
            return Ok(());
        }

        let check_sql = find_checksum_query(backend.dialect());
        for migration in &self.migrations {
            let id_param = [DbValue::from(migration.id.as_str())];
            let stored_checksum = backend.query_scalar_params(check_sql, &id_param).await?;
            if let Some(actual) = stored_checksum {
                let expected = migration.checksum();
                if actual.is_empty() || actual != expected {
                    return Err(PersistenceError::MigrationChecksumMismatch {
                        migration: migration.id.clone(),
                        expected,
                        actual,
                    });
                }
            }
        }
        Ok(())
    }

    /// Executes all unapplied pending migrations in order on any [`DatabaseBackend`].
    pub async fn run_pending_backend<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<MigrationSummary, PersistenceError> {
        let dialect = backend.dialect();
        let ddl = migrations_schema_ddl(dialect);
        let check_sql = find_checksum_query(dialect);
        let insert_sql = insert_migration_query(dialect);

        if dialect == SqlDialect::Postgres {
            let mut tx = backend.begin_transaction().await?;
            tx.execute(PG_ADVISORY_LOCK).await?;
            tx.execute(ddl).await?;
            ensure_applied_order_column_tx(&tx, dialect).await?;

            let mut applied = Vec::new();
            for migration in &self.migrations {
                let id_param = [DbValue::from(migration.id.as_str())];
                let stored_checksum = tx.query_scalar_params(check_sql, &id_param).await?;
                if let Some(actual) = stored_checksum {
                    let expected = migration.checksum();
                    if actual.is_empty() || actual != expected {
                        return Err(PersistenceError::MigrationChecksumMismatch {
                            migration: migration.id.clone(),
                            expected,
                            actual,
                        });
                    }
                    continue;
                }

                if migration.non_transactional {
                    // Why: `CREATE INDEX CONCURRENTLY` and similar statements cannot run
                    // inside a transaction block. Commit the ledger transaction (releasing
                    // the transaction-scoped advisory lock), run the statement directly, then
                    // reopen the ledger transaction and re-check under the lock.
                    let Some(sql) = &migration.up_sql else {
                        continue;
                    };
                    tx.commit().await?;
                    backend
                        .execute(sql)
                        .await
                        .map_err(|err| PersistenceError::MigrationError {
                            migration: migration.id.clone(),
                            message: err.to_string(),
                        })?;
                    tx = backend.begin_transaction().await?;
                    tx.execute(PG_ADVISORY_LOCK).await?;
                    if let Some(actual) = tx.query_scalar_params(check_sql, &id_param).await? {
                        let expected = migration.checksum();
                        if actual.is_empty() || actual != expected {
                            return Err(PersistenceError::MigrationChecksumMismatch {
                                migration: migration.id.clone(),
                                expected,
                                actual,
                            });
                        }
                        continue;
                    }
                } else if let Some(sql) = &migration.up_sql {
                    tx.execute(sql)
                        .await
                        .map_err(|err| PersistenceError::MigrationError {
                            migration: migration.id.clone(),
                            message: err.to_string(),
                        })?;
                }

                let now = parse_clock_or_now(tx.query_scalar(PG_CLOCK).await, &*self.clock);
                let next_order = next_applied_order_tx(&tx).await?;
                let params = [
                    DbValue::from(migration.id.as_str()),
                    DbValue::from(migration.description.as_str()),
                    DbValue::Int(now),
                    DbValue::from(migration.checksum().as_str()),
                    DbValue::Int(next_order),
                ];
                tx.execute_params(insert_sql, &params).await?;
                applied.push(migration.id.clone());
            }
            tx.commit().await?;
            return Ok(MigrationSummary { applied });
        }

        if dialect == SqlDialect::MySql {
            // Why: Acquire the database-wide `rume_migrations_lock` on a pinned session BEFORE
            // reading or mutating `rume_migrations`. If a MySQL backend (or wrapper) does not
            // expose `mysql_migration_pool()`, fail closed before mutating the database rather
            // than silently running unlocked. For each pending migration, pure InnoDB DML runs
            // atomically with its ledger insert inside an explicit transaction on the pinned
            // connection, while DDL (which implicitly commits in MySQL) runs directly followed
            // by an immediate ledger insert.
            #[cfg(feature = "mysql")]
            {
                let pool = backend.mysql_migration_pool().ok_or_else(|| {
                    PersistenceError::TransactionError(
                        "MySQL migrations require a session-pinned migration lock capability (mysql_migration_pool)"
                            .into(),
                    )
                })?;
                let mut guard = MysqlMigrationLockGuard::acquire(pool).await?;
                let mut applied = Vec::new();
                let run_res: Result<(), PersistenceError> = async {
                    let conn = guard.conn_mut()?;
                    mysql_conn_execute_raw(conn, ddl).await?;
                    ensure_applied_order_column_mysql(conn).await?;
                    for migration in &self.migrations {
                        let id_param = [DbValue::from(migration.id.as_str())];
                        let stored_checksum =
                            mysql_conn_query_scalar_params(conn, check_sql, &id_param).await?;
                        if let Some(actual) = stored_checksum {
                            let expected = migration.checksum();
                            if actual.is_empty() || actual != expected {
                                return Err(PersistenceError::MigrationChecksumMismatch {
                                    migration: migration.id.clone(),
                                    expected,
                                    actual,
                                });
                            }
                        } else {
                            let is_transactional_dml = match &migration.up_sql {
                                Some(sql) => {
                                    !crate::persistence::backend::mysql_sql_causes_implicit_commit(
                                        sql,
                                    )?
                                }
                                None => true,
                            };
                            if is_transactional_dml {
                                mysql_conn_execute_raw(conn, MYSQL_START_TRANSACTION).await?;
                                let dml_res: Result<(), PersistenceError> = async {
                                    if let Some(sql) = &migration.up_sql {
                                        mysql_conn_execute_raw(conn, sql).await.map_err(|err| {
                                            PersistenceError::MigrationError {
                                                migration: migration.id.clone(),
                                                message: err.to_string(),
                                            }
                                        })?;
                                    }
                                    let now = parse_clock_or_now(
                                        mysql_conn_query_scalar_params(conn, MYSQL_CLOCK, &[])
                                            .await,
                                        &*self.clock,
                                    );
                                    let next_order = next_applied_order_mysql(conn).await?;
                                    let params = [
                                        DbValue::from(migration.id.as_str()),
                                        DbValue::from(migration.description.as_str()),
                                        DbValue::Int(now),
                                        DbValue::from(migration.checksum().as_str()),
                                        DbValue::Int(next_order),
                                    ];
                                    mysql_conn_execute_params(conn, insert_sql, &params).await?;
                                    Ok(())
                                }
                                .await;
                                match dml_res {
                                    Ok(()) => {
                                        mysql_conn_execute_raw(conn, COMMIT_SQL).await?;
                                    }
                                    Err(err) => {
                                        if let Err(rollback_err) =
                                            mysql_conn_execute_raw(conn, ROLLBACK_SQL).await
                                        {
                                            tracing::warn!(
                                                error = %rollback_err,
                                                "failed to roll back MySQL migration transaction"
                                            );
                                        }
                                        return Err(err);
                                    }
                                }
                            } else {
                                if let Some(sql) = &migration.up_sql {
                                    mysql_conn_execute_raw(conn, sql).await.map_err(|err| {
                                        PersistenceError::MigrationError {
                                            migration: migration.id.clone(),
                                            message: err.to_string(),
                                        }
                                    })?;
                                }
                                let now = parse_clock_or_now(
                                    mysql_conn_query_scalar_params(conn, MYSQL_CLOCK, &[]).await,
                                    &*self.clock,
                                );
                                let next_order = next_applied_order_mysql(conn).await?;
                                let params = [
                                    DbValue::from(migration.id.as_str()),
                                    DbValue::from(migration.description.as_str()),
                                    DbValue::Int(now),
                                    DbValue::from(migration.checksum().as_str()),
                                    DbValue::Int(next_order),
                                ];
                                mysql_conn_execute_params(conn, insert_sql, &params).await?;
                            }
                            applied.push(migration.id.clone());
                        }
                    }
                    Ok(())
                }
                .await;

                return match run_res {
                    Ok(()) => {
                        guard.release().await?;
                        Ok(MigrationSummary { applied })
                    }
                    Err(err) => {
                        // Why: Explicitly release the session-bound lock before returning `Err`
                        // so callers probing `IS_FREE_LOCK` immediately never race with `Drop`.
                        if let Err(release_err) = guard.release().await {
                            tracing::warn!(
                                error = %release_err,
                                "failed to release MySQL migration lock after migration error"
                            );
                        }
                        Err(err)
                    }
                };
            }

            #[cfg(not(feature = "mysql"))]
            return Err(PersistenceError::TransactionError(
                "MySQL migrations require the `mysql` feature for session-pinned locking".into(),
            ));
        }

        if dialect == SqlDialect::Sqlite {
            let tx = backend.begin_immediate_transaction().await?;
            // Set PRAGMA busy_timeout on the exact transaction connection rather than an arbitrary pooled connection.
            tx.execute(SQLITE_BUSY_TIMEOUT).await?;
            tx.execute(ddl).await?;
            ensure_applied_order_column_tx(&tx, dialect).await?;

            let mut applied = Vec::new();
            for migration in &self.migrations {
                let id_param = [DbValue::from(migration.id.as_str())];
                let stored_checksum = tx.query_scalar_params(check_sql, &id_param).await?;
                if let Some(actual) = stored_checksum {
                    let expected = migration.checksum();
                    if actual.is_empty() || actual != expected {
                        return Err(PersistenceError::MigrationChecksumMismatch {
                            migration: migration.id.clone(),
                            expected,
                            actual,
                        });
                    }
                } else {
                    if let Some(sql) = &migration.up_sql {
                        tx.execute(sql)
                            .await
                            .map_err(|err| PersistenceError::MigrationError {
                                migration: migration.id.clone(),
                                message: err.to_string(),
                            })?;
                    }
                    let now = parse_clock_or_now(tx.query_scalar(SQLITE_CLOCK).await, &*self.clock);
                    let next_order = next_applied_order_tx(&tx).await?;
                    let params = [
                        DbValue::from(migration.id.as_str()),
                        DbValue::from(migration.description.as_str()),
                        DbValue::Int(now),
                        DbValue::from(migration.checksum().as_str()),
                        DbValue::Int(next_order),
                    ];
                    tx.execute_params(insert_sql, &params).await?;
                    applied.push(migration.id.clone());
                }
            }
            tx.commit().await?;
            return Ok(MigrationSummary { applied });
        }

        backend.execute(ddl).await?;
        ensure_applied_order_column_backend(backend).await?;

        let mut applied = Vec::new();
        for migration in &self.migrations {
            let id_param = [DbValue::from(migration.id.as_str())];
            let stored_checksum = backend.query_scalar_params(check_sql, &id_param).await?;
            if let Some(actual) = stored_checksum {
                let expected = migration.checksum();
                if actual.is_empty() || actual != expected {
                    return Err(PersistenceError::MigrationChecksumMismatch {
                        migration: migration.id.clone(),
                        expected,
                        actual,
                    });
                }
            } else {
                let tx = backend.begin_transaction().await?;
                if let Some(sql) = &migration.up_sql {
                    tx.execute(sql)
                        .await
                        .map_err(|err| PersistenceError::MigrationError {
                            migration: migration.id.clone(),
                            message: err.to_string(),
                        })?;
                }
                // Why: every current `SqlDialect` variant returns early above; this fallback
                // is unreachable today but records injectable wall-clock time if a future
                // dialect variant is added without its own early-return branch.
                let now = self.clock.now().timestamp();
                let next_order = next_applied_order_tx(&tx).await?;
                let params = [
                    DbValue::from(migration.id.as_str()),
                    DbValue::from(migration.description.as_str()),
                    DbValue::Int(now),
                    DbValue::from(migration.checksum().as_str()),
                    DbValue::Int(next_order),
                ];
                tx.execute_params(insert_sql, &params).await?;
                tx.commit().await?;
                applied.push(migration.id.clone());
            }
        }

        Ok(MigrationSummary { applied })
    }

    /// Rolls back the most recently applied migration on any [`DatabaseBackend`].
    pub async fn rollback_last_backend<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<Option<String>, PersistenceError> {
        let dialect = backend.dialect();
        let ddl = migrations_schema_ddl(dialect);
        let delete_sql = delete_migration_query(dialect);

        if dialect == SqlDialect::Postgres {
            let mut tx = backend.begin_transaction().await?;
            tx.execute(PG_ADVISORY_LOCK).await?;
            tx.execute(ddl).await?;
            ensure_applied_order_column_tx(&tx, dialect).await?;

            let applied_rows = fetch_applied_order_rows_tx(&tx).await?;
            if let Some(migration) = select_rollback_target(&self.migrations, &applied_rows) {
                let down_sql = migration
                    .down_sql
                    .as_deref()
                    .ok_or_else(|| PersistenceError::IrreversibleMigration(migration.id.clone()))?;
                let id_param = [DbValue::from(migration.id.as_str())];
                if migration.non_transactional {
                    // Why: a non-transactional up statement (e.g. `CREATE INDEX CONCURRENTLY`)
                    // pairs with a non-transactional down statement (e.g. `DROP INDEX
                    // CONCURRENTLY`), which PostgreSQL also rejects inside a transaction.
                    tx.commit().await?;
                    backend.execute(down_sql).await.map_err(|err| {
                        PersistenceError::MigrationError {
                            migration: migration.id.clone(),
                            message: err.to_string(),
                        }
                    })?;
                    tx = backend.begin_transaction().await?;
                    tx.execute(PG_ADVISORY_LOCK).await?;
                } else {
                    tx.execute(down_sql)
                        .await
                        .map_err(|err| PersistenceError::MigrationError {
                            migration: migration.id.clone(),
                            message: err.to_string(),
                        })?;
                }
                tx.execute_params(delete_sql, &id_param).await?;
                tx.commit().await?;
                return Ok(Some(migration.id.clone()));
            }
            tx.commit().await?;
            return Ok(None);
        }

        if dialect == SqlDialect::MySql {
            // Why: See `run_pending_backend` MySQL branch — require session-pinned `GET_LOCK`
            // via `mysql_migration_pool()` before reading or mutating `rume_migrations`, wrap
            // pure InnoDB DML `down_sql` + ledger delete in a transaction, and run DDL directly.
            #[cfg(feature = "mysql")]
            {
                let pool = backend.mysql_migration_pool().ok_or_else(|| {
                    PersistenceError::TransactionError(
                        "MySQL migrations require a session-pinned migration lock capability (mysql_migration_pool)"
                            .into(),
                    )
                })?;
                let mut guard = MysqlMigrationLockGuard::acquire(pool).await?;
                let mut rolled_back = None;
                let run_res: Result<(), PersistenceError> = async {
                    let conn = guard.conn_mut()?;
                    mysql_conn_execute_raw(conn, ddl).await?;
                    ensure_applied_order_column_mysql(conn).await?;
                    let applied_rows = fetch_applied_order_rows_mysql(conn).await?;
                    if let Some(migration) = select_rollback_target(&self.migrations, &applied_rows)
                    {
                        let down_sql = migration.down_sql.as_deref().ok_or_else(|| {
                            PersistenceError::IrreversibleMigration(migration.id.clone())
                        })?;
                        let id_param = [DbValue::from(migration.id.as_str())];
                        let is_transactional_dml =
                            !crate::persistence::backend::mysql_sql_causes_implicit_commit(
                                down_sql,
                            )?;
                        if is_transactional_dml {
                            mysql_conn_execute_raw(conn, MYSQL_START_TRANSACTION).await?;
                            let dml_res: Result<(), PersistenceError> = async {
                                mysql_conn_execute_raw(conn, down_sql)
                                    .await
                                    .map_err(|err| PersistenceError::MigrationError {
                                        migration: migration.id.clone(),
                                        message: err.to_string(),
                                    })?;
                                mysql_conn_execute_params(conn, delete_sql, &id_param).await?;
                                Ok(())
                            }
                            .await;
                            match dml_res {
                                Ok(()) => {
                                    mysql_conn_execute_raw(conn, COMMIT_SQL).await?;
                                }
                                Err(err) => {
                                    if let Err(rollback_err) =
                                        mysql_conn_execute_raw(conn, ROLLBACK_SQL).await
                                    {
                                        tracing::warn!(
                                            error = %rollback_err,
                                            "failed to roll back MySQL migration transaction"
                                        );
                                    }
                                    return Err(err);
                                }
                            }
                        } else {
                            mysql_conn_execute_raw(conn, down_sql)
                                .await
                                .map_err(|err| PersistenceError::MigrationError {
                                    migration: migration.id.clone(),
                                    message: err.to_string(),
                                })?;
                            mysql_conn_execute_params(conn, delete_sql, &id_param).await?;
                        }
                        rolled_back = Some(migration.id.clone());
                    }
                    Ok(())
                }
                .await;

                return match run_res {
                    Ok(()) => {
                        guard.release().await?;
                        Ok(rolled_back)
                    }
                    Err(err) => {
                        if let Err(release_err) = guard.release().await {
                            tracing::warn!(
                                error = %release_err,
                                "failed to release MySQL migration lock after rollback error"
                            );
                        }
                        Err(err)
                    }
                };
            }

            #[cfg(not(feature = "mysql"))]
            return Err(PersistenceError::TransactionError(
                "MySQL migrations require the `mysql` feature for session-pinned locking".into(),
            ));
        }

        if dialect == SqlDialect::Sqlite {
            let tx = backend.begin_immediate_transaction().await?;
            // Set PRAGMA busy_timeout on the exact transaction connection rather than an arbitrary pooled connection.
            tx.execute(SQLITE_BUSY_TIMEOUT).await?;
            tx.execute(ddl).await?;
            ensure_applied_order_column_tx(&tx, dialect).await?;

            let applied_rows = fetch_applied_order_rows_tx(&tx).await?;
            if let Some(migration) = select_rollback_target(&self.migrations, &applied_rows) {
                let down_sql = migration
                    .down_sql
                    .as_deref()
                    .ok_or_else(|| PersistenceError::IrreversibleMigration(migration.id.clone()))?;
                let id_param = [DbValue::from(migration.id.as_str())];
                tx.execute(down_sql)
                    .await
                    .map_err(|err| PersistenceError::MigrationError {
                        migration: migration.id.clone(),
                        message: err.to_string(),
                    })?;
                tx.execute_params(delete_sql, &id_param).await?;
                tx.commit().await?;
                return Ok(Some(migration.id.clone()));
            }
            tx.commit().await?;
            return Ok(None);
        }

        backend.execute(ddl).await?;

        let tx = backend.begin_transaction().await?;
        ensure_applied_order_column_tx(&tx, dialect).await?;
        let applied_rows = fetch_applied_order_rows_tx(&tx).await?;
        if let Some(migration) = select_rollback_target(&self.migrations, &applied_rows) {
            let Some(sql) = &migration.down_sql else {
                return Err(PersistenceError::IrreversibleMigration(
                    migration.id.clone(),
                ));
            };
            let id_param = [DbValue::from(migration.id.as_str())];
            tx.execute(sql)
                .await
                .map_err(|err| PersistenceError::MigrationError {
                    migration: migration.id.clone(),
                    message: err.to_string(),
                })?;
            tx.execute_params(delete_sql, &id_param).await?;
            tx.commit().await?;
            return Ok(Some(migration.id.clone()));
        }
        tx.commit().await?;

        Ok(None)
    }

    /// Preflight verification on any [`DatabaseBackend`]: fails closed if any registered migrations have not been applied.
    pub async fn verify_no_pending_backend<B: DatabaseBackend>(
        &self,
        backend: &B,
    ) -> Result<(), PersistenceError> {
        let ddl = migrations_schema_ddl(backend.dialect());
        backend.execute(ddl).await?;

        let check_sql = find_checksum_query(backend.dialect());
        let mut pending = Vec::new();
        for migration in &self.migrations {
            let id_param = [DbValue::from(migration.id.as_str())];
            let stored_checksum = backend.query_scalar_params(check_sql, &id_param).await?;
            if let Some(actual) = stored_checksum {
                let expected = migration.checksum();
                if actual.is_empty() || actual != expected {
                    return Err(PersistenceError::MigrationChecksumMismatch {
                        migration: migration.id.clone(),
                        expected,
                        actual,
                    });
                }
            } else {
                pending.push(migration.id.clone());
            }
        }

        if pending.is_empty() {
            Ok(())
        } else {
            Err(PersistenceError::PendingMigrations(pending))
        }
    }
}

#[cfg(feature = "mysql")]
fn bind_mysql_conn_params<'q>(
    mut query: sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments>,
    params: &'q [DbValue],
) -> sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments> {
    for param in params {
        query = match param {
            DbValue::Null => query.bind(None as Option<String>),
            DbValue::Text(s) => query.bind(s.as_str()),
            DbValue::Int(i) => query.bind(*i),
            DbValue::Float(f) => query.bind(*f),
            DbValue::Bool(b) => query.bind(*b),
            DbValue::Bytes(b) => query.bind(b.as_slice()),
        };
    }
    query
}

#[cfg(feature = "mysql")]
fn extract_mysql_scalar(row: &sqlx::mysql::MySqlRow) -> Option<String> {
    use sqlx::Row;
    if let Ok(val) = row.try_get::<String, _>(0) {
        return Some(val);
    }
    if let Ok(val) = row.try_get::<i64, _>(0) {
        return Some(val.to_string());
    }
    if let Ok(val) = row.try_get::<u64, _>(0) {
        return Some(val.to_string());
    }
    if let Ok(val) = row.try_get::<i32, _>(0) {
        return Some(val.to_string());
    }
    if let Ok(val) = row.try_get::<bool, _>(0) {
        return Some(val.to_string());
    }
    None
}

#[cfg(feature = "mysql")]
pub(super) async fn mysql_conn_execute_raw(
    conn: &mut sqlx::MySqlConnection,
    sql: &str,
) -> Result<u64, PersistenceError> {
    let res = sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(conn)
        .await
        .map_err(crate::persistence::backend::map_sqlx_error)?;
    Ok(res.rows_affected())
}

#[cfg(feature = "mysql")]
async fn mysql_conn_execute_params(
    conn: &mut sqlx::MySqlConnection,
    sql: &str,
    params: &[DbValue],
) -> Result<u64, PersistenceError> {
    let query = bind_mysql_conn_params(sqlx::query(sqlx::AssertSqlSafe(sql)), params);
    let res = query
        .execute(conn)
        .await
        .map_err(crate::persistence::backend::map_sqlx_error)?;
    Ok(res.rows_affected())
}

#[cfg(feature = "mysql")]
pub(super) async fn mysql_conn_query_scalar_params(
    conn: &mut sqlx::MySqlConnection,
    sql: &str,
    params: &[DbValue],
) -> Result<Option<String>, PersistenceError> {
    let query = bind_mysql_conn_params(sqlx::query(sqlx::AssertSqlSafe(sql.trim())), params);
    let row = query
        .fetch_optional(conn)
        .await
        .map_err(crate::persistence::backend::map_sqlx_error)?;
    Ok(row.and_then(|r| extract_mysql_scalar(&r)))
}

/// Rolls back any transaction still open on the pinned session, then releases the named lock.
///
/// Why: a cancelled migration (or a failed explicit `ROLLBACK`, whose result the migration loops
/// discard) can leave `START TRANSACTION` open. SQLx only `ping()`s a connection before reusing
/// it from the pool, so the next borrower would run inside that open transaction, see
/// uncommitted migration rows, and could `COMMIT` them without their ledger row. `ROLLBACK` with
/// no open transaction is a no-op in MySQL, so issuing it unconditionally needs no extra state
/// tracking. If `ROLLBACK` fails, `RELEASE_LOCK` is skipped and the error is returned so the
/// caller detaches the session (MySQL then discards the transaction and drops the lock itself).
/// Revisit if the pool gains an `after_release` hook that resets session state.
#[cfg(feature = "mysql")]
async fn mysql_rollback_then_unlock(
    conn: &mut sqlx::MySqlConnection,
) -> Result<Option<String>, PersistenceError> {
    mysql_conn_execute_raw(conn, ROLLBACK_SQL).await?;
    mysql_conn_query_scalar_params(conn, MYSQL_MIGRATION_UNLOCK, &[]).await
}

/// Acquisition / ownership state of [`MysqlMigrationLockGuard`].
#[cfg(feature = "mysql")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum MysqlLockState {
    /// `GET_LOCK` is in-flight or returned an indeterminate transport error; the session may
    /// hold `rume_migrations_lock` on the server, so dropping in this state MUST detach and
    /// close the physical connection rather than returning it to the pool.
    Acquiring,
    /// `GET_LOCK` returned `"1"`; session definitely holds `rume_migrations_lock`.
    Locked,
    /// `RELEASE_LOCK` returned `"1"` or `GET_LOCK` definitively returned non-`"1"`.
    Released,
}

/// RAII guard owning a pinned MySQL pool connection while `rume_migrations_lock` is held.
///
/// Why: MySQL `GET_LOCK`/`RELEASE_LOCK` are session-bound (`CONNECTION_ID()`), and MySQL DDL
/// implicitly auto-commits every statement. Pinning a single `PoolConnection<MySql>` directly via
/// `DatabaseBackend::mysql_migration_pool()` keeps lock acquisition, per-migration execution
/// (transactional for pure InnoDB DML, direct for implicit-commit DDL), and lock release on the
/// same physical session.
#[cfg(feature = "mysql")]
struct MysqlMigrationLockGuard {
    conn: Option<sqlx::pool::PoolConnection<sqlx::MySql>>,
    state: MysqlLockState,
}

#[cfg(feature = "mysql")]
impl MysqlMigrationLockGuard {
    async fn acquire(pool: &sqlx::MySqlPool) -> Result<Self, PersistenceError> {
        let conn = pool
            .acquire()
            .await
            .map_err(crate::persistence::backend::map_sqlx_error)?;
        // Why: mark `Acquiring` BEFORE awaiting `GET_LOCK` so cancelling the future after
        // MySQL receives `GET_LOCK` (or hitting a transport error) detaches the physical
        // connection in `Drop` instead of returning a potentially-locked session to the pool.
        let mut guard = Self {
            conn: Some(conn),
            state: MysqlLockState::Acquiring,
        };
        let lock_res =
            mysql_conn_query_scalar_params(guard.conn_mut()?, MYSQL_MIGRATION_LOCK, &[]).await?;
        match lock_res.as_deref() {
            Some("1") => {}
            // The lock SQL returns this sentinel when the session has no selected database,
            // because `DATABASE()` (used to derive the lock name) is NULL. Surface it as an
            // explicit error instead of an indistinguishable acquisition timeout.
            Some(msg) if msg.starts_with("rume_migration_lock:") => {
                guard.state = MysqlLockState::Released;
                return Err(PersistenceError::TransactionError(msg.to_string()));
            }
            _ => {
                // Definitive non-acquisition (`0` or `NULL`): session does not hold the lock,
                // so it is safe to return the connection to the pool.
                guard.state = MysqlLockState::Released;
                return Err(PersistenceError::Timeout);
            }
        }
        guard.state = MysqlLockState::Locked;
        Ok(guard)
    }

    fn conn_mut(&mut self) -> Result<&mut sqlx::MySqlConnection, PersistenceError> {
        self.conn.as_deref_mut().ok_or_else(|| {
            PersistenceError::TransactionError("MySQL migration connection already released".into())
        })
    }

    async fn release(mut self) -> Result<(), PersistenceError> {
        if self.state != MysqlLockState::Locked {
            return Ok(());
        }
        let unlock_res = mysql_rollback_then_unlock(self.conn_mut()?).await;
        // Why: disarm only after awaiting cleanup so cancellation mid-unlock still triggers
        // `Drop` cleanup. Only return the connection to the pool when `ROLLBACK` succeeded AND
        // `RELEASE_LOCK` affirmatively returned `"1"`; otherwise detach and close the session so
        // MySQL discards any open transaction and drops any named lock it still holds.
        self.state = MysqlLockState::Released;
        // Why: 1 means released, 0 means this session did not hold it, and NULL
        // means the lock no longer exists - in all three cases the session holds
        // no lock, so the connection is safe to return to the pool. Detaching
        // here would make an immediate `IS_FREE_LOCK` probe race with the server
        // closing the socket. Only a transport error warrants detaching.
        let released = matches!(&unlock_res, Ok(Some(s)) if s == "1")
            || matches!(&unlock_res, Ok(Some(_)) | Ok(None));
        if released {
            let _ = self.conn.take();
        } else if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }

        match unlock_res {
            Ok(Some(s)) if s == "1" => Ok(()),
            Ok(other) => Err(PersistenceError::TransactionError(format!(
                "failed to release MySQL migration lock: RELEASE_LOCK returned {other:?}"
            ))),
            Err(err) => Err(err),
        }
    }
}

#[cfg(feature = "mysql")]
impl Drop for MysqlMigrationLockGuard {
    fn drop(&mut self) {
        match self.state {
            MysqlLockState::Released => {}
            MysqlLockState::Acquiring => {
                if let Some(conn) = self.conn.take() {
                    // Acquisition outcome is unknown (cancelled or transport error); close the
                    // physical session so MySQL releases any lock it may have granted.
                    drop(conn.detach());
                }
            }
            MysqlLockState::Locked => {
                if let Some(mut conn) = self.conn.take() {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        // Why: Cancellation-safe cleanup matching `MysqlTransaction::drop`; if
                        // `RELEASE_LOCK` does not affirmatively return `"1"`, detach the
                        // connection so MySQL closes the session and drops the named lock.
                        handle.spawn(async move {
                            let res = mysql_rollback_then_unlock(&mut conn).await;
                            if !matches!(res, Ok(Some(ref s)) if s == "1") {
                                drop(conn.detach());
                            }
                        });
                    } else {
                        drop(conn.detach());
                    }
                }
            }
        }
    }
}

#[cfg(all(test, feature = "mysql"))]
mod mysql_migration_lock_tests {
    use super::{MYSQL_MIGRATION_LOCK, MYSQL_MIGRATION_UNLOCK};

    #[test]
    fn migration_lock_name_is_shared_and_within_get_lock_limit() {
        const NAME_EXPR: &str = "CONCAT('rume_mig:', SUBSTRING(SHA2(DATABASE(), 224), 1, 55))";
        assert!(
            MYSQL_MIGRATION_LOCK.contains(NAME_EXPR),
            "lock SQL must derive the hashed lock name"
        );
        assert!(
            MYSQL_MIGRATION_UNLOCK.contains(NAME_EXPR),
            "unlock SQL must derive the same hashed lock name"
        );
        // `GET_LOCK` rejects names longer than 64 characters, so the fixed prefix plus the
        // truncated 224-bit hash digest must fit exactly.
        assert!("rume_mig:".len() + 55 <= 64);
    }
}
