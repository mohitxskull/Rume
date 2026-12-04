//! Webhook delivery persistence (`InMemoryWebhookDeliveryStore`, `SqlWebhookDeliveryStore`).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::sql;
use chrono::{DateTime, Utc};
use rume_data::persistence::migration::{Migration, Migrator};
use rume_data::persistence::{DatabaseBackend, DatabaseTransaction, DbRow, DbValue, SqlDialect};

use super::WebhookError;
use crate::outbox::repository::BoxFuture;

/// Lifecycle status of an outbound webhook delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookDeliveryStatus {
    /// Queued for initial delivery or scheduled for retry.
    Pending,
    /// Claimed by a dispatcher worker and currently in flight.
    InFlight,
    /// Successfully delivered (2xx HTTP response).
    Delivered,
    /// Permanently failed after exhausting retry attempts.
    Failed,
}

impl WebhookDeliveryStatus {
    /// Returns the database string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
        }
    }

    /// Parses a database string representation.
    pub fn parse(s: &str) -> Result<Self, WebhookError> {
        match s {
            "pending" => Ok(Self::Pending),
            "in_flight" | "inflight" => Ok(Self::InFlight),
            "delivered" => Ok(Self::Delivered),
            "failed" => Ok(Self::Failed),
            other => Err(WebhookError::Store(format!(
                "unknown webhook delivery status: {other}"
            ))),
        }
    }
}

/// Persisted log record for an outbound webhook delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookDeliveryRecord {
    /// Unique delivery identifier.
    pub id: String,
    /// Target [`super::WebhookEndpoint`] identifier.
    pub endpoint_id: String,
    /// Event type name.
    pub event_type: String,
    /// Serialized JSON payload body.
    pub payload: String,
    /// Current delivery status.
    pub status: WebhookDeliveryStatus,
    /// Number of delivery attempts made so far.
    pub attempt: u32,
    /// Scheduled timestamp for the next retry, if pending.
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// Summary of the most recent HTTP response or transport error.
    pub last_response: Option<String>,
    /// Record creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Record last-update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Storage contract for outbound webhook delivery logs.
pub trait WebhookDeliveryStore: std::fmt::Debug + Send + Sync + 'static {
    /// Inserts or updates a webhook delivery record.
    fn upsert(&self, record: WebhookDeliveryRecord) -> BoxFuture<'_, Result<(), WebhookError>>;

    /// Fetches a webhook delivery record by ID.
    fn get(&self, id: &str) -> BoxFuture<'_, Result<Option<WebhookDeliveryRecord>, WebhookError>>;

    /// Lists all delivery records for a given endpoint ID.
    fn list_by_endpoint(
        &self,
        endpoint_id: &str,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>>;

    /// Lists pending delivery records due on or before `now`, up to `limit`.
    fn list_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>>;

    /// Atomically claims up to `limit` due pending (or lease-expired `InFlight`) delivery records,
    /// transitioning them to [`WebhookDeliveryStatus::InFlight`] for `lease_duration`.
    fn claim_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>>;

    /// Conditionally updates a webhook delivery record only if its persisted status is still
    /// [`WebhookDeliveryStatus::InFlight`] AND its persisted lease timestamp (`next_attempt_at`)
    /// still matches `expected_lease`.
    ///
    /// Returns `Ok(true)` if the record was transitioned, or `Ok(false)` if another worker
    /// already reclaimed or finalized the record after this worker's lease expired (`RC-02`).
    fn complete_delivery(
        &self,
        record: WebhookDeliveryRecord,
        expected_lease: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<bool, WebhookError>>;
}

/// In-memory [`WebhookDeliveryStore`] for tests and single-node development.
#[derive(Debug, Default)]
pub struct InMemoryWebhookDeliveryStore {
    records: RwLock<HashMap<String, WebhookDeliveryRecord>>,
}

impl InMemoryWebhookDeliveryStore {
    /// Creates a new empty [`InMemoryWebhookDeliveryStore`].
    pub fn new() -> Self {
        Self::default()
    }
}

impl WebhookDeliveryStore for InMemoryWebhookDeliveryStore {
    fn upsert(&self, record: WebhookDeliveryRecord) -> BoxFuture<'_, Result<(), WebhookError>> {
        Box::pin(async move {
            let mut guard = self
                .records
                .write()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            guard.insert(record.id.clone(), record);
            Ok(())
        })
    }

    fn get(&self, id: &str) -> BoxFuture<'_, Result<Option<WebhookDeliveryRecord>, WebhookError>> {
        let id = id.to_string();
        Box::pin(async move {
            let guard = self
                .records
                .read()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            Ok(guard.get(&id).cloned())
        })
    }

    fn list_by_endpoint(
        &self,
        endpoint_id: &str,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        let endpoint_id = endpoint_id.to_string();
        Box::pin(async move {
            let guard = self
                .records
                .read()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            let mut items: Vec<WebhookDeliveryRecord> = guard
                .values()
                .filter(|r| r.endpoint_id == endpoint_id)
                .cloned()
                .collect();
            items.sort_by_key(|r| r.created_at);
            Ok(items)
        })
    }

    fn list_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        Box::pin(async move {
            let guard = self
                .records
                .read()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            let mut items: Vec<WebhookDeliveryRecord> = guard
                .values()
                .filter(|r| {
                    r.status == WebhookDeliveryStatus::Pending
                        && r.next_attempt_at.is_none_or(|due| due <= now)
                })
                .cloned()
                .collect();
            items.sort_by_key(|r| r.created_at);
            items.truncate(limit);
            Ok(items)
        })
    }

    fn claim_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        Box::pin(async move {
            let mut guard = self
                .records
                .write()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            let mut due_ids: Vec<(DateTime<Utc>, String)> = guard
                .values()
                .filter(|r| {
                    (r.status == WebhookDeliveryStatus::Pending
                        && r.next_attempt_at.is_none_or(|due| due <= now))
                        || (r.status == WebhookDeliveryStatus::InFlight
                            && r.next_attempt_at.is_some_and(|exp| exp <= now))
                })
                .map(|r| (r.created_at, r.id.clone()))
                .collect();
            due_ids.sort_by_key(|(created_at, _)| *created_at);
            due_ids.truncate(limit);

            let lease_delta = chrono::Duration::from_std(lease_duration).unwrap_or_default();
            let lease_until = now + lease_delta;
            let mut claimed = Vec::with_capacity(due_ids.len());
            for (_, id) in due_ids {
                if let Some(record) = guard.get_mut(&id) {
                    record.status = WebhookDeliveryStatus::InFlight;
                    record.next_attempt_at = Some(lease_until);
                    record.updated_at = now;
                    claimed.push(record.clone());
                }
            }
            Ok(claimed)
        })
    }

    fn complete_delivery(
        &self,
        record: WebhookDeliveryRecord,
        expected_lease: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<bool, WebhookError>> {
        Box::pin(async move {
            let mut guard = self
                .records
                .write()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            match guard.get_mut(&record.id) {
                Some(existing)
                    if existing.status == WebhookDeliveryStatus::InFlight
                        && existing.next_attempt_at == expected_lease =>
                {
                    *existing = record;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }
}

fn format_ts(dialect: SqlDialect, dt: DateTime<Utc>) -> String {
    match dialect {
        SqlDialect::MySql => dt.format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
        SqlDialect::Postgres => dt.to_rfc3339(),
        // Why: SQLite compares `TEXT` timestamps lexicographically. `DateTime::to_rfc3339`
        // omits fractional seconds when subsec == 0 (`...00Z` vs `...00.500000Z`), and
        // `'Z'` (ASCII 90) > `'.'` (ASCII 46), which inverts chronological ordering (`RC-31`).
        // Fixed-width 6-digit fractional UTC ensures strict lexicographic ordering.
        SqlDialect::Sqlite => dt.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
    }
}

fn parse_ts(raw: &str) -> Result<DateTime<Utc>, WebhookError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| WebhookError::Store(format!("invalid timestamp '{raw}': {e}")))
}

fn decode_delivery_row(row: &DbRow) -> Result<WebhookDeliveryRecord, WebhookError> {
    let map_err = |e: rume_data::persistence::PersistenceError| WebhookError::Store(e.to_string());
    let id: String = row.get("id").map_err(map_err)?;
    let endpoint_id: String = row.get("endpoint_id").map_err(map_err)?;
    let event_type: String = row.get("event_type").map_err(map_err)?;
    let payload: String = row.get("payload").map_err(map_err)?;
    let status_raw: String = row.get("status").map_err(map_err)?;
    let attempt_i64: i64 = row.get("attempt").map_err(map_err)?;
    let next_attempt_raw: Option<String> = row.get_opt("next_attempt_at").map_err(map_err)?;
    let last_response: Option<String> = row.get_opt("last_response").map_err(map_err)?;
    let created_raw: String = row.get("created_at").map_err(map_err)?;
    let updated_raw: String = row.get("updated_at").map_err(map_err)?;

    Ok(WebhookDeliveryRecord {
        id,
        endpoint_id,
        event_type,
        payload,
        status: WebhookDeliveryStatus::parse(&status_raw)?,
        attempt: u32::try_from(attempt_i64.max(0)).unwrap_or(u32::MAX),
        next_attempt_at: next_attempt_raw.as_deref().map(parse_ts).transpose()?,
        last_response,
        created_at: parse_ts(&created_raw)?,
        updated_at: parse_ts(&updated_raw)?,
    })
}

/// Migration identifier for the webhook deliveries table.
pub const WEBHOOK_DELIVERIES_MIGRATION_ID: &str = "20261204_102_rume_webhook_deliveries";

/// Returns the webhook-delivery schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    vec![Migration::from_sql(
        WEBHOOK_DELIVERIES_MIGRATION_ID,
        "Initialize Rume webhook deliveries table",
        dialect.select(
            sql::PG_WEBHOOK_DELIVERIES_SCHEMA,
            sql::MYSQL_WEBHOOK_DELIVERIES_SCHEMA,
            sql::SQLITE_WEBHOOK_DELIVERIES_SCHEMA,
        ),
    )]
}

/// Persistent SQL [`WebhookDeliveryStore`] across SQLite, PostgreSQL, and MySQL.
#[derive(Debug, Clone)]
pub struct SqlWebhookDeliveryStore<B: DatabaseBackend> {
    backend: Arc<B>,
}

impl<B: DatabaseBackend> SqlWebhookDeliveryStore<B> {
    /// Creates a new [`SqlWebhookDeliveryStore`] backed by `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }

    /// Runs the webhook-delivery migrations and returns a store over `backend`.
    pub async fn from_migrated(backend: Arc<B>) -> Result<Self, WebhookError> {
        Migrator::new()
            .add_migrations(migrations(backend.dialect()))
            .run_pending_backend(backend.as_ref())
            .await
            .map_err(|e| WebhookError::Store(e.to_string()))?;
        Ok(Self::new(backend))
    }
}

impl<B: DatabaseBackend> WebhookDeliveryStore for SqlWebhookDeliveryStore<B> {
    fn upsert(&self, record: WebhookDeliveryRecord) -> BoxFuture<'_, Result<(), WebhookError>> {
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let stmt = dialect.select(
                sql::PG_WEBHOOK_DELIVERIES_UPSERT,
                sql::MYSQL_WEBHOOK_DELIVERIES_UPSERT,
                sql::SQLITE_WEBHOOK_DELIVERIES_UPSERT,
            );
            let next_attempt_val = match record.next_attempt_at {
                Some(dt) => DbValue::Text(format_ts(dialect, dt)),
                None => DbValue::Null,
            };
            let last_response_val = match record.last_response {
                Some(s) => DbValue::Text(s),
                None => DbValue::Null,
            };
            let params = [
                DbValue::Text(record.id),
                DbValue::Text(record.endpoint_id),
                DbValue::Text(record.event_type),
                DbValue::Text(record.payload),
                DbValue::Text(record.status.as_str().to_string()),
                DbValue::Int(i64::from(record.attempt)),
                next_attempt_val,
                last_response_val,
                DbValue::Text(format_ts(dialect, record.created_at)),
                DbValue::Text(format_ts(dialect, record.updated_at)),
            ];
            self.backend
                .execute_params(stmt, &params)
                .await
                .map(|_| ())
                .map_err(|e| WebhookError::Store(e.to_string()))
        })
    }

    fn get(&self, id: &str) -> BoxFuture<'_, Result<Option<WebhookDeliveryRecord>, WebhookError>> {
        let id = id.to_string();
        Box::pin(async move {
            let stmt = self.backend.dialect().select(
                sql::PG_WEBHOOK_DELIVERIES_GET,
                sql::MYSQL_WEBHOOK_DELIVERIES_GET,
                sql::SQLITE_WEBHOOK_DELIVERIES_GET,
            );
            let row = self
                .backend
                .fetch_optional(stmt, &[DbValue::Text(id)])
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            row.as_ref().map(decode_delivery_row).transpose()
        })
    }

    fn list_by_endpoint(
        &self,
        endpoint_id: &str,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        let endpoint_id = endpoint_id.to_string();
        Box::pin(async move {
            let stmt = self.backend.dialect().select(
                sql::PG_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT,
                sql::MYSQL_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT,
                sql::SQLITE_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT,
            );
            let rows = self
                .backend
                .fetch_all(stmt, &[DbValue::Text(endpoint_id)])
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            rows.iter().map(decode_delivery_row).collect()
        })
    }

    fn list_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let stmt = dialect.select(
                sql::PG_WEBHOOK_DELIVERIES_LIST_DUE,
                sql::MYSQL_WEBHOOK_DELIVERIES_LIST_DUE,
                sql::SQLITE_WEBHOOK_DELIVERIES_LIST_DUE,
            );
            let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
            let rows = self
                .backend
                .fetch_all(
                    stmt,
                    &[
                        DbValue::Text(format_ts(dialect, now)),
                        DbValue::Int(limit_i64),
                    ],
                )
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            rows.iter().map(decode_delivery_row).collect()
        })
    }

    fn claim_due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let dialect = self.backend.dialect();
            let lease_delta = chrono::Duration::from_std(lease_duration).unwrap_or_default();
            let lease_until = now + lease_delta;
            let now_str = format_ts(dialect, now);
            let lease_until_str = format_ts(dialect, lease_until);
            let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

            if dialect == SqlDialect::MySql {
                let tx = self
                    .backend
                    .begin_transaction()
                    .await
                    .map_err(|e| WebhookError::Store(e.to_string()))?;
                let rows = tx
                    .fetch_all(
                        sql::MYSQL_WEBHOOK_DELIVERIES_CLAIM_DUE_SELECT,
                        &[
                            DbValue::Text(now_str.clone()),
                            DbValue::Text(now_str.clone()),
                            DbValue::Int(limit_i64),
                        ],
                    )
                    .await
                    .map_err(|e| WebhookError::Store(e.to_string()))?;
                let mut claimed = Vec::with_capacity(rows.len());
                for row in &rows {
                    let mut record = decode_delivery_row(row)?;
                    tx.execute_params(
                        sql::MYSQL_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE,
                        &[
                            DbValue::Text(lease_until_str.clone()),
                            DbValue::Text(now_str.clone()),
                            DbValue::Text(record.id.clone()),
                        ],
                    )
                    .await
                    .map_err(|e| WebhookError::Store(e.to_string()))?;
                    record.status = WebhookDeliveryStatus::InFlight;
                    record.next_attempt_at = Some(lease_until);
                    record.updated_at = now;
                    claimed.push(record);
                }
                tx.commit()
                    .await
                    .map_err(|e| WebhookError::Store(e.to_string()))?;
                return Ok(claimed);
            }

            // Why: MySQL returned above via the locked-claim transaction path, so
            // this branch only distinguishes PostgreSQL from SQLite.
            let stmt = if dialect == SqlDialect::Postgres {
                sql::PG_WEBHOOK_DELIVERIES_CLAIM_DUE
            } else {
                sql::SQLITE_WEBHOOK_DELIVERIES_CLAIM_DUE
            };
            let rows = self
                .backend
                .fetch_all(
                    stmt,
                    &[
                        DbValue::Text(now_str),
                        DbValue::Text(lease_until_str),
                        DbValue::Int(limit_i64),
                    ],
                )
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            let mut claimed: Vec<WebhookDeliveryRecord> = rows
                .iter()
                .map(decode_delivery_row)
                .collect::<Result<_, _>>()?;
            claimed.sort_by_key(|r| r.created_at);
            Ok(claimed)
        })
    }

    fn complete_delivery(
        &self,
        record: WebhookDeliveryRecord,
        expected_lease: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<bool, WebhookError>> {
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let stmt = dialect.select(
                sql::PG_WEBHOOK_DELIVERIES_COMPLETE,
                sql::MYSQL_WEBHOOK_DELIVERIES_COMPLETE,
                sql::SQLITE_WEBHOOK_DELIVERIES_COMPLETE,
            );
            let next_attempt_val = match record.next_attempt_at {
                Some(dt) => DbValue::Text(format_ts(dialect, dt)),
                None => DbValue::Null,
            };
            let last_response_val = match record.last_response {
                Some(s) => DbValue::Text(s),
                None => DbValue::Null,
            };
            let expected_lease_val = match expected_lease {
                Some(dt) => DbValue::Text(format_ts(dialect, dt)),
                None => DbValue::Null,
            };
            let mut params = vec![
                DbValue::Text(record.status.as_str().to_string()),
                DbValue::Int(i64::from(record.attempt)),
                next_attempt_val,
                last_response_val,
                DbValue::Text(format_ts(dialect, record.updated_at)),
                DbValue::Text(record.id),
                expected_lease_val.clone(),
            ];
            if dialect == SqlDialect::MySql {
                // Why: MySQL positional `?` references `expected_lease` twice in
                // `((? IS NULL AND next_attempt_at IS NULL) OR next_attempt_at = CAST(? AS DATETIME(6)))`.
                params.push(expected_lease_val);
            }
            let affected = self
                .backend
                .execute_params(stmt, &params)
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            Ok(affected > 0)
        })
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rume_data::persistence::{DatabaseConfig, SqliteBackend};

    #[tokio::test]
    async fn sqlite_webhook_timestamps_compare_chronologically_across_whole_and_fractional_seconds()
    {
        let backend = Arc::new(
            SqliteBackend::new(&DatabaseConfig::new(":memory:"))
                .await
                .expect("sqlite memory"),
        );
        let store = SqlWebhookDeliveryStore::from_migrated(backend)
            .await
            .expect("ensure_schema");

        // Whole-second timestamp (12:00:00.000000Z) vs fractional (12:00:00.500000Z).
        // With unpadded RFC 3339, "...00Z" > "...00.250000Z" because ASCII 'Z' (90) > '.' (46),
        // which would falsely hide the whole-second record from `list_due` at 12:00:00.250Z.
        let t_whole = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();
        let t_query = t_whole + chrono::Duration::milliseconds(250);
        let t_later = t_whole + chrono::Duration::milliseconds(500);

        assert_eq!(
            format_ts(SqlDialect::Sqlite, t_whole),
            "2026-11-27T12:00:00.000000Z"
        );
        assert!(format_ts(SqlDialect::Sqlite, t_whole) < format_ts(SqlDialect::Sqlite, t_query));
        assert!(format_ts(SqlDialect::Sqlite, t_query) < format_ts(SqlDialect::Sqlite, t_later));

        let due_record = WebhookDeliveryRecord {
            id: "wh-whole".into(),
            endpoint_id: "ep-1".into(),
            event_type: "order.created".into(),
            payload: "{}".into(),
            status: WebhookDeliveryStatus::Pending,
            attempt: 0,
            next_attempt_at: Some(t_whole),
            last_response: None,
            created_at: t_whole,
            updated_at: t_whole,
        };
        let future_record = WebhookDeliveryRecord {
            id: "wh-future".into(),
            endpoint_id: "ep-1".into(),
            event_type: "order.created".into(),
            payload: "{}".into(),
            status: WebhookDeliveryStatus::Pending,
            attempt: 0,
            next_attempt_at: Some(t_later),
            last_response: None,
            created_at: t_later,
            updated_at: t_later,
        };

        store.upsert(due_record).await.expect("upsert due");
        store.upsert(future_record).await.expect("upsert future");

        let due = store.list_due(t_query, 10).await.expect("list_due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, "wh-whole");

        let claimed = store
            .claim_due(t_query, 10, Duration::from_secs(30))
            .await
            .expect("claim_due");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, "wh-whole");
    }
}
