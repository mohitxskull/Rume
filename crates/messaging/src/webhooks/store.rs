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

/// Hard cap on delivery attempts before a reclaimed webhook is dead-lettered.
///
/// The dispatcher's [`RetryPolicy`](crate::jobs::RetryPolicy) normally fails a
/// delivery earlier; this bound only stops an expired lease from looping forever.
pub const WEBHOOK_MAX_DELIVERY_ATTEMPTS: u32 = 5;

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
    /// Token identifying which worker currently holds this delivery's lease.
    pub lease_token: Option<String>,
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

    /// Extends the lease of an in-flight delivery held by `lease_token`.
    ///
    /// Returns `false` when the token no longer owns an in-flight record.
    fn renew_lease(
        &self,
        id: &str,
        lease_token: &str,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<bool, WebhookError>>;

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
                    if record.status == WebhookDeliveryStatus::InFlight {
                        record.attempt = record.attempt.saturating_add(1);
                        if record.attempt >= WEBHOOK_MAX_DELIVERY_ATTEMPTS {
                            record.status = WebhookDeliveryStatus::Failed;
                            record.next_attempt_at = None;
                            record.lease_token = None;
                            record.updated_at = now;
                            continue;
                        }
                    }
                    record.status = WebhookDeliveryStatus::InFlight;
                    record.next_attempt_at = Some(lease_until);
                    record.lease_token = Some(rume_foundation::id::uuid_v4().to_string());
                    record.updated_at = now;
                    claimed.push(record.clone());
                }
            }
            Ok(claimed)
        })
    }

    fn renew_lease(
        &self,
        id: &str,
        lease_token: &str,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<bool, WebhookError>> {
        let id = id.to_string();
        let lease_token = lease_token.to_string();
        Box::pin(async move {
            let mut guard = self
                .records
                .write()
                .map_err(|e| WebhookError::Store(format!("webhook store lock poisoned: {e}")))?;
            let Some(record) = guard.get_mut(&id) else {
                return Ok(false);
            };
            if record.status != WebhookDeliveryStatus::InFlight
                || record.lease_token.as_deref() != Some(lease_token.as_str())
            {
                return Ok(false);
            }
            let lease_delta = chrono::Duration::from_std(lease_duration).unwrap_or_default();
            record.next_attempt_at = Some(Utc::now() + lease_delta);
            Ok(true)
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
                        && existing.next_attempt_at == expected_lease
                        && existing.lease_token == record.lease_token =>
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
    let lease_token: Option<String> = row.get_opt("lease_token").map_err(map_err)?;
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
        lease_token,
        created_at: parse_ts(&created_raw)?,
        updated_at: parse_ts(&updated_raw)?,
    })
}

/// Migration identifier for the webhook deliveries table.
pub const WEBHOOK_DELIVERIES_MIGRATION_ID: &str = "20261204_102_rume_webhook_deliveries";

/// Migration identifier for the webhook delivery lease columns.
pub const WEBHOOK_DELIVERY_LEASES_MIGRATION_ID: &str = "20261206_101_rume_webhook_delivery_leases";

/// Every SQL asset of the webhook-delivery store, one set per dialect.
///
/// Adding a dialect is a compile error in [`DialectAssets::for_dialect`];
/// adding an asset is a compile error until all three sets provide it.
#[derive(Clone, Copy)]
struct WebhookDeliverySql {
    schema: &'static str,
    lease_schema: &'static str,
    lease_down: &'static str,
    upsert: &'static str,
    get: &'static str,
    list_by_endpoint: &'static str,
    list_due: &'static str,
    claim_select: &'static str,
    claim_update: &'static str,
    claim_fail: &'static str,
    renew_lease: &'static str,
    complete: &'static str,
}

static WEBHOOK_DELIVERY_SQL: rume_data::persistence::DialectAssets<WebhookDeliverySql> =
    rume_data::persistence::DialectAssets::new(
        WebhookDeliverySql {
            schema: sql::PG_WEBHOOK_DELIVERIES_SCHEMA,
            lease_schema: sql::PG_WEBHOOK_DELIVERIES_LEASE_SCHEMA,
            lease_down: sql::PG_WEBHOOK_DELIVERIES_LEASE_DOWN,
            upsert: sql::PG_WEBHOOK_DELIVERIES_UPSERT,
            get: sql::PG_WEBHOOK_DELIVERIES_GET,
            list_by_endpoint: sql::PG_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT,
            list_due: sql::PG_WEBHOOK_DELIVERIES_LIST_DUE,
            claim_select: sql::PG_WEBHOOK_DELIVERIES_CLAIM_DUE_SELECT,
            claim_update: sql::PG_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE,
            claim_fail: sql::PG_WEBHOOK_DELIVERIES_CLAIM_FAIL,
            renew_lease: sql::PG_WEBHOOK_DELIVERIES_RENEW_LEASE,
            complete: sql::PG_WEBHOOK_DELIVERIES_COMPLETE,
        },
        WebhookDeliverySql {
            schema: sql::MYSQL_WEBHOOK_DELIVERIES_SCHEMA,
            lease_schema: sql::MYSQL_WEBHOOK_DELIVERIES_LEASE_SCHEMA,
            lease_down: sql::MYSQL_WEBHOOK_DELIVERIES_LEASE_DOWN,
            upsert: sql::MYSQL_WEBHOOK_DELIVERIES_UPSERT,
            get: sql::MYSQL_WEBHOOK_DELIVERIES_GET,
            list_by_endpoint: sql::MYSQL_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT,
            list_due: sql::MYSQL_WEBHOOK_DELIVERIES_LIST_DUE,
            claim_select: sql::MYSQL_WEBHOOK_DELIVERIES_CLAIM_DUE_SELECT,
            claim_update: sql::MYSQL_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE,
            claim_fail: sql::MYSQL_WEBHOOK_DELIVERIES_CLAIM_FAIL,
            renew_lease: sql::MYSQL_WEBHOOK_DELIVERIES_RENEW_LEASE,
            complete: sql::MYSQL_WEBHOOK_DELIVERIES_COMPLETE,
        },
        WebhookDeliverySql {
            schema: sql::SQLITE_WEBHOOK_DELIVERIES_SCHEMA,
            lease_schema: sql::SQLITE_WEBHOOK_DELIVERIES_LEASE_SCHEMA,
            lease_down: sql::SQLITE_WEBHOOK_DELIVERIES_LEASE_DOWN,
            upsert: sql::SQLITE_WEBHOOK_DELIVERIES_UPSERT,
            get: sql::SQLITE_WEBHOOK_DELIVERIES_GET,
            list_by_endpoint: sql::SQLITE_WEBHOOK_DELIVERIES_LIST_BY_ENDPOINT,
            list_due: sql::SQLITE_WEBHOOK_DELIVERIES_LIST_DUE,
            claim_select: sql::SQLITE_WEBHOOK_DELIVERIES_CLAIM_DUE,
            claim_update: sql::SQLITE_WEBHOOK_DELIVERIES_CLAIM_DUE_UPDATE,
            claim_fail: sql::SQLITE_WEBHOOK_DELIVERIES_CLAIM_FAIL,
            renew_lease: sql::SQLITE_WEBHOOK_DELIVERIES_RENEW_LEASE,
            complete: sql::SQLITE_WEBHOOK_DELIVERIES_COMPLETE,
        },
    );

/// Returns the webhook-delivery schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    vec![
        Migration::from_sql(
            WEBHOOK_DELIVERIES_MIGRATION_ID,
            "Initialize Rume webhook deliveries table",
            WEBHOOK_DELIVERY_SQL.for_dialect(dialect).schema,
        ),
        Migration::from_sql(
            WEBHOOK_DELIVERY_LEASES_MIGRATION_ID,
            "Add lease fencing to Rume webhook deliveries",
            WEBHOOK_DELIVERY_SQL.for_dialect(dialect).lease_schema,
        )
        .with_down(WEBHOOK_DELIVERY_SQL.for_dialect(dialect).lease_down),
    ]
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
            let stmt = WEBHOOK_DELIVERY_SQL.for_dialect(dialect).upsert;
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
                match record.lease_token {
                    Some(token) => DbValue::Text(token),
                    None => DbValue::Null,
                },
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
            let stmt = WEBHOOK_DELIVERY_SQL.for_dialect(self.backend.dialect()).get;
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
            let stmt = WEBHOOK_DELIVERY_SQL
                .for_dialect(self.backend.dialect())
                .list_by_endpoint;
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
            let stmt = WEBHOOK_DELIVERY_SQL.for_dialect(dialect).list_due;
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
        _now: DateTime<Utc>,
        limit: usize,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<Vec<WebhookDeliveryRecord>, WebhookError>> {
        Box::pin(async move {
            if limit == 0 {
                return Ok(Vec::new());
            }
            let dialect = self.backend.dialect();
            let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
            let lease_ms = i64::try_from(lease_duration.as_millis()).unwrap_or(i64::MAX);
            let lease_micros = i64::try_from(lease_duration.as_micros()).unwrap_or(i64::MAX);

            // Why: select and stamp share one transaction with row locks, and
            // the database clock decides what is due. A skewed worker cannot
            // claim a live lease or leave an expired one stuck.
            let tx = match dialect {
                SqlDialect::MySql => self.backend.begin_transaction().await,
                _ => self.backend.begin_immediate_transaction().await,
            }
            .map_err(|e| WebhookError::Store(e.to_string()))?;

            let assets = WEBHOOK_DELIVERY_SQL.for_dialect(dialect);
            let (select, update, fail) =
                (assets.claim_select, assets.claim_update, assets.claim_fail);

            let rows = match tx.fetch_all(select, &[DbValue::Int(limit_i64)]).await {
                Ok(rows) => rows,
                Err(err) => {
                    let _ = tx.rollback().await;
                    return Err(WebhookError::Store(err.to_string()));
                }
            };

            let mut claimed = Vec::with_capacity(rows.len());
            for row in &rows {
                let mut record = decode_delivery_row(row)?;
                let reclaiming = record.status == WebhookDeliveryStatus::InFlight;
                let attempt = if reclaiming {
                    record.attempt.saturating_add(1)
                } else {
                    record.attempt
                };

                if reclaiming && attempt >= WEBHOOK_MAX_DELIVERY_ATTEMPTS {
                    let params = match dialect {
                        SqlDialect::MySql => vec![
                            DbValue::Text("max delivery attempts exceeded".to_string()),
                            DbValue::Text(record.id.clone()),
                        ],
                        _ => vec![
                            DbValue::Text(record.id.clone()),
                            DbValue::Text("max delivery attempts exceeded".to_string()),
                        ],
                    };
                    if let Err(err) = tx.execute_params(fail, &params).await {
                        let _ = tx.rollback().await;
                        return Err(WebhookError::Store(err.to_string()));
                    }
                    continue;
                }

                let token = rume_foundation::id::uuid_v4().to_string();
                let lease = match dialect {
                    SqlDialect::MySql => DbValue::Int(lease_micros),
                    SqlDialect::Sqlite => DbValue::Float(lease_duration.as_secs_f64()),
                    _ => DbValue::Int(lease_ms),
                };
                let params = match dialect {
                    SqlDialect::MySql => vec![
                        DbValue::Int(i64::from(attempt)),
                        DbValue::Text(token.clone()),
                        lease.clone(),
                        lease,
                        DbValue::Text(record.id.clone()),
                    ],
                    _ => vec![
                        DbValue::Text(record.id.clone()),
                        DbValue::Int(i64::from(attempt)),
                        DbValue::Text(token.clone()),
                        lease,
                    ],
                };
                if let Err(err) = tx.execute_params(update, &params).await {
                    let _ = tx.rollback().await;
                    return Err(WebhookError::Store(err.to_string()));
                }

                // Why: the lease is stamped by the database clock, so re-read the
                // row instead of guessing. `next_attempt_at` is the lease the
                // dispatcher presents when completing the delivery; returning the
                // pre-claim value would let a stale worker pass the fence.
                let refreshed = match tx
                    .fetch_optional(assets.get, &[DbValue::Text(record.id.clone())])
                    .await
                {
                    Ok(row) => row,
                    Err(err) => {
                        let _ = tx.rollback().await;
                        return Err(WebhookError::Store(err.to_string()));
                    }
                };
                let Some(refreshed) = refreshed else {
                    let _ = tx.rollback().await;
                    return Err(WebhookError::Store(format!(
                        "claimed webhook delivery {} disappeared",
                        record.id
                    )));
                };
                record = decode_delivery_row(&refreshed)?;
                claimed.push(record);
            }

            tx.commit()
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            Ok(claimed)
        })
    }

    fn renew_lease(
        &self,
        id: &str,
        lease_token: &str,
        lease_duration: Duration,
    ) -> BoxFuture<'_, Result<bool, WebhookError>> {
        let id = id.to_string();
        let lease_token = lease_token.to_string();
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let stmt = WEBHOOK_DELIVERY_SQL.for_dialect(dialect).renew_lease;
            let params = match dialect {
                SqlDialect::MySql => vec![
                    DbValue::Int(i64::try_from(lease_duration.as_micros()).unwrap_or(i64::MAX)),
                    DbValue::Text(id.to_string()),
                    DbValue::Text(lease_token.to_string()),
                ],
                SqlDialect::Sqlite => vec![
                    DbValue::Text(id.to_string()),
                    DbValue::Text(lease_token.to_string()),
                    DbValue::Float(lease_duration.as_secs_f64()),
                ],
                SqlDialect::Postgres => vec![
                    DbValue::Text(id.to_string()),
                    DbValue::Text(lease_token.to_string()),
                    DbValue::Int(i64::try_from(lease_duration.as_millis()).unwrap_or(i64::MAX)),
                ],
            };
            let affected = self
                .backend
                .execute_params(stmt, &params)
                .await
                .map_err(|e| WebhookError::Store(e.to_string()))?;
            Ok(affected > 0)
        })
    }

    fn complete_delivery(
        &self,
        record: WebhookDeliveryRecord,
        expected_lease: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, Result<bool, WebhookError>> {
        Box::pin(async move {
            let dialect = self.backend.dialect();
            let stmt = WEBHOOK_DELIVERY_SQL.for_dialect(dialect).complete;
            let next_attempt_val = match record.next_attempt_at {
                Some(dt) => DbValue::Text(format_ts(dialect, dt)),
                None => DbValue::Null,
            };
            let last_response_val = match record.last_response {
                Some(s) => DbValue::Text(s),
                None => DbValue::Null,
            };
            let lease_token_val = match record.lease_token {
                Some(token) => DbValue::Text(token),
                None => DbValue::Null,
            };
            let params = vec![
                DbValue::Text(record.status.as_str().to_string()),
                DbValue::Int(i64::from(record.attempt)),
                next_attempt_val,
                last_response_val,
                DbValue::Text(format_ts(dialect, record.updated_at)),
                DbValue::Text(record.id),
                lease_token_val,
                match expected_lease {
                    Some(dt) => DbValue::Text(format_ts(dialect, dt)),
                    None => DbValue::Null,
                },
            ];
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

    fn record(id: &str, status: WebhookDeliveryStatus, attempt: u32) -> WebhookDeliveryRecord {
        let now = Utc::now();
        WebhookDeliveryRecord {
            id: id.into(),
            endpoint_id: "ep-1".into(),
            event_type: "order.created".into(),
            payload: "{}".into(),
            status,
            attempt,
            next_attempt_at: Some(now - chrono::Duration::seconds(10)),
            last_response: Some("HTTP 500".into()),
            lease_token: Some("old-token".into()),
            created_at: now - chrono::Duration::seconds(60),
            updated_at: now - chrono::Duration::seconds(60),
        }
    }

    async fn expire_lease<B: DatabaseBackend>(backend: &B, id: &str) {
        backend
            .execute_params(
                "UPDATE rume_webhook_deliveries SET lease_expires_at = ? WHERE id = ?",
                &[
                    DbValue::Text(format_ts(
                        backend.dialect(),
                        Utc::now() - chrono::Duration::seconds(1),
                    )),
                    DbValue::Text(id.to_string()),
                ],
            )
            .await
            .expect("expire lease");
    }

    #[tokio::test]
    async fn expired_in_flight_webhook_increments_attempt_and_dead_letters_poison_pill() {
        let backend = Arc::new(
            SqliteBackend::new(&DatabaseConfig::new(":memory:"))
                .await
                .expect("sqlite memory"),
        );
        let store = SqlWebhookDeliveryStore::from_migrated(Arc::clone(&backend))
            .await
            .expect("ensure_schema");
        store
            .upsert(record(
                "poison",
                WebhookDeliveryStatus::InFlight,
                WEBHOOK_MAX_DELIVERY_ATTEMPTS - 1,
            ))
            .await
            .expect("upsert");
        expire_lease(backend.as_ref(), "poison").await;

        let claimed = store
            .claim_due(Utc::now(), 10, Duration::from_secs(30))
            .await
            .expect("claim due");
        assert!(claimed.is_empty(), "poison pill must not be claimed again");
        let failed = store.get("poison").await.expect("get").expect("present");
        assert_eq!(failed.status, WebhookDeliveryStatus::Failed);
        assert!(failed.lease_token.is_none());
    }

    #[tokio::test]
    async fn stale_lease_token_cannot_complete_reclaimed_webhook_delivery() {
        let backend = Arc::new(
            SqliteBackend::new(&DatabaseConfig::new(":memory:"))
                .await
                .expect("sqlite memory"),
        );
        let store = SqlWebhookDeliveryStore::from_migrated(Arc::clone(&backend))
            .await
            .expect("ensure_schema");
        let stale = record("del-1", WebhookDeliveryStatus::InFlight, 0);
        store.upsert(stale.clone()).await.expect("upsert");
        expire_lease(backend.as_ref(), "del-1").await;

        let claimed = store
            .claim_due(Utc::now(), 10, Duration::from_secs(30))
            .await
            .expect("claim due");
        assert_eq!(claimed.len(), 1);
        let mut fresh = claimed.into_iter().next().unwrap();
        assert_ne!(fresh.lease_token, stale.lease_token);
        assert_eq!(fresh.attempt, 1);

        assert!(
            !store
                .complete_delivery(stale, None)
                .await
                .expect("stale complete"),
            "the previous worker's token must not finalize the reclaimed delivery"
        );
        // A worker holding the token but a different lease must not finalize.
        let lease = fresh.next_attempt_at.expect("claimed lease");
        assert!(
            !store
                .complete_delivery(fresh.clone(), Some(lease + chrono::Duration::seconds(1)))
                .await
                .expect("mismatched lease complete"),
            "a stale lease timestamp must not finalize the delivery"
        );

        fresh.status = WebhookDeliveryStatus::Delivered;
        fresh.next_attempt_at = None;
        assert!(
            store
                .complete_delivery(fresh, None)
                .await
                .expect("fresh complete")
        );
    }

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
        let fixed = Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();
        assert_eq!(
            format_ts(SqlDialect::Sqlite, fixed),
            "2026-11-27T12:00:00.000000Z"
        );
        assert!(
            format_ts(SqlDialect::Sqlite, fixed)
                < format_ts(
                    SqlDialect::Sqlite,
                    fixed + chrono::Duration::milliseconds(250)
                )
        );
        assert!(
            format_ts(
                SqlDialect::Sqlite,
                fixed + chrono::Duration::milliseconds(250)
            ) < format_ts(
                SqlDialect::Sqlite,
                fixed + chrono::Duration::milliseconds(500)
            )
        );

        // Why: claim_due now uses the database clock, so the fixtures must be
        // relative to the real clock rather than a fixed past instant.
        let t_whole = Utc::now() - chrono::Duration::seconds(60);
        let t_query = Utc::now();
        let t_later = Utc::now() + chrono::Duration::seconds(60);

        let due_record = WebhookDeliveryRecord {
            id: "wh-whole".into(),
            endpoint_id: "ep-1".into(),
            event_type: "order.created".into(),
            payload: "{}".into(),
            status: WebhookDeliveryStatus::Pending,
            attempt: 0,
            next_attempt_at: Some(t_whole),
            last_response: None,
            lease_token: None,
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
            lease_token: None,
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
