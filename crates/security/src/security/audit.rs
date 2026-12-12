//! Structured audit logging for compliance, security events, and actor activity tracking.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use thiserror::Error;

/// Status outcome of an audited event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditStatus {
    /// Action succeeded.
    Success,
    /// Action failed due to validation or server error.
    Failure,
    /// Action was denied due to missing permissions or authentication.
    Denied,
}

/// An immutable, structured audit log entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    /// Unique record ID.
    pub id: String,
    /// Epoch timestamp in milliseconds.
    pub timestamp_ms: u64,
    /// Identifier of the actor executing the action (if authenticated).
    pub actor_id: Option<String>,
    /// Action performed (e.g. "auth.login", "user.create", "settings.update").
    pub action: String,
    /// Target entity type (e.g. "user", "organization", "api_key").
    pub target_type: String,
    /// Specific target identifier.
    pub target_id: Option<String>,
    /// Client IP address.
    pub ip_address: Option<String>,
    /// Outcome status.
    pub status: AuditStatus,
    /// Structured contextual metadata.
    pub metadata: BTreeMap<String, String>,
}

impl AuditRecord {
    /// Creates a new audit log record with an automatic UUID v4 and the given
    /// epoch-millisecond timestamp.
    pub fn new(
        now_epoch_ms: u64,
        action: impl Into<String>,
        target_type: impl Into<String>,
        status: AuditStatus,
    ) -> Self {
        Self {
            id: rume_foundation::id::uuid_v4().to_string(),
            timestamp_ms: now_epoch_ms,
            actor_id: None,
            action: action.into(),
            target_type: target_type.into(),
            target_id: None,
            ip_address: None,
            status,
            metadata: BTreeMap::new(),
        }
    }

    /// Attaches an actor ID.
    pub fn with_actor(mut self, actor_id: impl Into<String>) -> Self {
        self.actor_id = Some(actor_id.into());
        self
    }

    /// Attaches a target ID.
    pub fn with_target(mut self, target_id: impl Into<String>) -> Self {
        self.target_id = Some(target_id.into());
        self
    }

    /// Attaches a client IP address.
    pub fn with_ip(mut self, ip: impl Into<String>) -> Self {
        self.ip_address = Some(ip.into());
        self
    }

    /// Attaches metadata key-value pair.
    pub fn with_meta(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
}

/// Errors occurring during audit log recording.
#[derive(Debug, Error)]
pub enum AuditError {
    /// Underlying storage or sink failure.
    #[error("audit sink error: {0}")]
    Sink(String),
}

/// Boxed future alias for async audit logging.
pub type AuditFuture<'a> = Pin<Box<dyn Future<Output = Result<(), AuditError>> + Send + 'a>>;

use rume_data::persistence::backend::DatabaseBackend;

/// Returns the append-only audit-log migrations for `dialect`.
///
/// The audit schema is owned by `rume-data` (shared across crates); this wrapper
/// keeps the subsystem reachable from the security module that uses it.
pub fn migrations(
    dialect: rume_data::persistence::SqlDialect,
) -> Vec<rume_data::persistence::migration::Migration> {
    rume_data::persistence::migration::audit_migrations(dialect)
}

/// Trait implemented by audit log sinks (database, syslog, Kafka).
pub trait AuditLogger: Debug + Send + Sync + 'static {
    /// Records an audit log event.
    fn record<'a>(&'a self, record: AuditRecord) -> AuditFuture<'a>;
}

/// Persistent audit logger storing events in a relational database table via any [`DatabaseBackend`].
#[derive(Debug, Clone)]
pub struct SqlAuditLogger<B: DatabaseBackend> {
    backend: B,
}

/// Audit-log schema DDL, one asset per dialect.
static AUDIT_SCHEMA: rume_data::persistence::DialectAssets<&'static str> =
    rume_data::persistence::DialectAssets::new(
        crate::sql::PG_AUDIT_SCHEMA,
        crate::sql::MYSQL_AUDIT_SCHEMA,
        crate::sql::SQLITE_AUDIT_SCHEMA,
    );

impl<B: DatabaseBackend> SqlAuditLogger<B> {
    /// Schema DDL for audit log table in PostgreSQL.
    pub const POSTGRES_SCHEMA: &'static str = crate::sql::PG_AUDIT_SCHEMA;
    /// Schema DDL for audit log table in MySQL.
    pub const MYSQL_SCHEMA: &'static str = crate::sql::MYSQL_AUDIT_SCHEMA;
    /// Schema DDL for audit log table in SQLite.
    pub const SQLITE_SCHEMA: &'static str = crate::sql::SQLITE_AUDIT_SCHEMA;

    /// Count query for total recorded audit logs.
    pub const AUDIT_COUNT_SQL: &'static str = crate::sql::AUDIT_COUNT_SQL;

    /// Returns the schema DDL for the specified dialect.
    // Why: Removed the unused generic `SCHEMA` alias because audit table DDL is
    // dialect-specific and callers must resolve it via `schema_for_dialect`.
    pub fn schema_for_dialect(dialect: rume_data::persistence::SqlDialect) -> &'static str {
        AUDIT_SCHEMA.for_dialect(dialect)
    }

    /// Creates a new SQL audit logger.
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    /// Runs the audit-log migrations and returns a logger over `backend`.
    pub async fn from_migrated(backend: B) -> Result<Self, AuditError> {
        rume_data::persistence::migration::Migrator::new()
            .add_migrations(migrations(backend.dialect()))
            .run_pending_backend(&backend)
            .await
            .map_err(|e| AuditError::Sink(e.to_string()))?;
        Ok(Self::new(backend))
    }

    /// Returns the underlying database backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Queries the total number of recorded audit logs.
    pub async fn count(&self) -> Result<usize, AuditError> {
        let count_str = self
            .backend
            .query_scalar(Self::AUDIT_COUNT_SQL)
            .await
            .map_err(|e| AuditError::Sink(e.to_string()))?
            .unwrap_or_else(|| "0".to_string());
        count_str
            .parse()
            .map_err(|e| AuditError::Sink(format!("{e}")))
    }
}

impl<B: DatabaseBackend> AuditLogger for SqlAuditLogger<B> {
    fn record<'a>(&'a self, record: AuditRecord) -> AuditFuture<'a> {
        Box::pin(async move {
            let status_str = match record.status {
                AuditStatus::Success => "success",
                AuditStatus::Denied => "denied",
                AuditStatus::Failure => "failure",
            };
            let redacted_metadata: BTreeMap<String, String> = record
                .metadata
                .iter()
                .map(|(k, v)| (k.clone(), rume_foundation::env::secrets::redact_value(k, v)))
                .collect();
            let meta_json = serde_json::to_string(&redacted_metadata)
                .map_err(|e| AuditError::Sink(e.to_string()))?;

            self.backend
                .record_audit_log(
                    &record.id,
                    &record.action,
                    &record.target_type,
                    status_str,
                    record.actor_id.as_deref(),
                    record.target_id.as_deref(),
                    record.ip_address.as_deref(),
                    &meta_json,
                    record.timestamp_ms as i64,
                )
                .await
                .map_err(|e| AuditError::Sink(e.to_string()))?;

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    use super::*;

    #[test]
    fn audit_record_keeps_the_supplied_timestamp() {
        let record = AuditRecord::new(1_234, "user.login", "user", AuditStatus::Success);
        assert_eq!(record.timestamp_ms, 1_234);
    }

    #[tokio::test]
    async fn secret_metadata_is_redacted_before_it_is_stored() {
        let backend = SqliteBackend::in_memory().await.expect("sqlite");
        let logger = SqlAuditLogger::from_migrated(backend.clone())
            .await
            .expect("migrate");

        let mut record = AuditRecord::new(
            rume_foundation::time::system_now_epoch_millis(),
            "auth.login",
            "session",
            AuditStatus::Success,
        );
        record.metadata.insert("password".into(), "hunter2".into());
        record
            .metadata
            .insert("api_key".into(), "sk_live_123".into());
        record.metadata.insert("route".into(), "/login".into());
        logger.record(record).await.expect("record");

        let stored: String = backend
            .query_scalar("SELECT metadata FROM rume_audit_log LIMIT 1")
            .await
            .expect("query")
            .expect("row");
        assert!(!stored.contains("hunter2"), "password leaked: {stored}");
        assert!(!stored.contains("sk_live_123"), "api key leaked: {stored}");
        assert!(
            stored.contains("/login"),
            "non-secret metadata lost: {stored}"
        );
    }
}
