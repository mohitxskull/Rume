//! SQL-backed [`FeatureFlagStore`] across SQLite, PostgreSQL, and MySQL.

use std::sync::Arc;

use crate::sql;
use rume_data::persistence::migration::{Migration, Migrator};
use rume_data::persistence::{DatabaseBackend, DbRow, DbValue, DialectAssets, SqlDialect};

use super::eval::{
    EvaluationContext, FeatureFlag, RolloutPercentage, TargetingRule, evaluate_flag,
};
use super::store::{BoxFuture, FeatureFlagStore, FlagError};

/// Migration identifier for the feature flags table.
pub const FEATURE_FLAGS_MIGRATION_ID: &str = "20261204_103_rume_feature_flags";

/// Every SQL asset of the feature-flag store, one set per dialect.
#[derive(Clone, Copy)]
struct FeatureFlagsSql {
    schema: &'static str,
    upsert: &'static str,
    get: &'static str,
    list_tenant: &'static str,
    list_global: &'static str,
    delete: &'static str,
}

static FEATURE_FLAGS_SQL: DialectAssets<FeatureFlagsSql> = DialectAssets::new(
    FeatureFlagsSql {
        schema: sql::PG_FEATURE_FLAGS_SCHEMA,
        upsert: sql::PG_FEATURE_FLAGS_UPSERT,
        get: sql::PG_FEATURE_FLAGS_GET,
        list_tenant: sql::PG_FEATURE_FLAGS_LIST_TENANT,
        list_global: sql::PG_FEATURE_FLAGS_LIST_GLOBAL,
        delete: sql::PG_FEATURE_FLAGS_DELETE,
    },
    FeatureFlagsSql {
        schema: sql::MYSQL_FEATURE_FLAGS_SCHEMA,
        upsert: sql::MYSQL_FEATURE_FLAGS_UPSERT,
        get: sql::MYSQL_FEATURE_FLAGS_GET,
        list_tenant: sql::MYSQL_FEATURE_FLAGS_LIST_TENANT,
        list_global: sql::MYSQL_FEATURE_FLAGS_LIST_GLOBAL,
        delete: sql::MYSQL_FEATURE_FLAGS_DELETE,
    },
    FeatureFlagsSql {
        schema: sql::SQLITE_FEATURE_FLAGS_SCHEMA,
        upsert: sql::SQLITE_FEATURE_FLAGS_UPSERT,
        get: sql::SQLITE_FEATURE_FLAGS_GET,
        list_tenant: sql::SQLITE_FEATURE_FLAGS_LIST_TENANT,
        list_global: sql::SQLITE_FEATURE_FLAGS_LIST_GLOBAL,
        delete: sql::SQLITE_FEATURE_FLAGS_DELETE,
    },
);

/// Returns the feature-flag schema migrations for `dialect`.
pub fn migrations(dialect: SqlDialect) -> Vec<Migration> {
    vec![Migration::from_sql(
        FEATURE_FLAGS_MIGRATION_ID,
        "Initialize Rume feature flags table",
        FEATURE_FLAGS_SQL.for_dialect(dialect).schema,
    )]
}

fn composite_id(tenant_id: Option<&str>, key: &str) -> String {
    // Why: SQL UNIQUE indexes treat NULLs as distinct, so global flags (`None`)
    // and tenant-scoped flags (`Some(tid)`) use disjoint length-prefixed framing
    // (`g:<key>` vs `t:<len>:<tid>:<key>`) to guarantee idempotent upserts across
    // SQLite, Postgres, and MySQL without sentinel or colon-split collisions (`RC-06`).
    match tenant_id {
        Some(tid) => format!("t:{}:{tid}:{key}", tid.len()),
        None => format!("g:{key}"),
    }
}

fn decode_flag_row(row: &DbRow) -> Result<FeatureFlag, FlagError> {
    let map_err = |e: rume_data::persistence::PersistenceError| FlagError::Store(e.to_string());
    let key: String = row.get("flag_key").map_err(map_err)?;
    let tenant_id: Option<String> = row.get_opt("tenant_id").map_err(map_err)?;
    let enabled: bool = row.get("enabled").map_err(map_err)?;
    let rollout_pct: i64 = row.get("rollout_pct").map_err(map_err)?;
    let rules_json: Option<String> = row.get_opt("rules").map_err(map_err)?;

    let rules: Vec<TargetingRule> = match rules_json {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw)
            .map_err(|e| FlagError::Serialization(format!("invalid rules JSON: {e}")))?,
        _ => Vec::new(),
    };

    let pct = u8::try_from(rollout_pct.clamp(0, 100)).unwrap_or(100);
    Ok(FeatureFlag {
        key,
        tenant_id,
        enabled,
        rollout: RolloutPercentage::new(pct),
        rules,
    })
}

/// Persistent SQL [`FeatureFlagStore`] across SQLite, PostgreSQL, and MySQL.
#[derive(Debug, Clone)]
pub struct SqlFeatureFlags<B: DatabaseBackend> {
    backend: Arc<B>,
}

impl<B: DatabaseBackend> SqlFeatureFlags<B> {
    /// Creates a new [`SqlFeatureFlags`] backed by `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }

    /// Runs the feature-flag migrations and returns a store over `backend`.
    pub async fn from_migrated(backend: Arc<B>) -> Result<Self, FlagError> {
        Migrator::new()
            .add_migrations(migrations(backend.dialect()))
            .run_pending_backend(backend.as_ref())
            .await
            .map_err(|e| FlagError::Store(e.to_string()))?;
        Ok(Self::new(backend))
    }
}

impl<B: DatabaseBackend> FeatureFlagStore for SqlFeatureFlags<B> {
    fn upsert_flag<'a>(&'a self, flag: FeatureFlag) -> BoxFuture<'a, Result<(), FlagError>> {
        Box::pin(async move {
            super::store::validate_flag_tenant(flag.tenant_id.as_deref())?;
            let id = composite_id(flag.tenant_id.as_deref(), &flag.key);
            let rules_json = serde_json::to_string(&flag.rules)
                .map_err(|e| FlagError::Serialization(e.to_string()))?;
            let stmt = FEATURE_FLAGS_SQL.for_dialect(self.backend.dialect()).upsert;
            let params = [
                DbValue::from(id),
                DbValue::from(flag.tenant_id.as_deref()),
                DbValue::from(flag.key.as_str()),
                DbValue::from(flag.enabled),
                DbValue::from(i64::from(flag.rollout.value())),
                DbValue::from(rules_json),
            ];
            self.backend
                .execute_params(stmt, &params)
                .await
                .map(|_| ())
                .map_err(|e| FlagError::Store(e.to_string()))
        })
    }

    fn get_flag<'a>(
        &'a self,
        key: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Option<FeatureFlag>, FlagError>> {
        Box::pin(async move {
            super::store::validate_flag_tenant(tenant_id)?;
            let id = composite_id(tenant_id, key);
            let stmt = FEATURE_FLAGS_SQL.for_dialect(self.backend.dialect()).get;
            let row = self
                .backend
                .fetch_optional(stmt, &[DbValue::from(id)])
                .await
                .map_err(|e| FlagError::Store(e.to_string()))?;
            row.as_ref().map(decode_flag_row).transpose()
        })
    }

    fn list_flags<'a>(
        &'a self,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<FeatureFlag>, FlagError>> {
        Box::pin(async move {
            super::store::validate_flag_tenant(tenant_id)?;
            let rows = match tenant_id {
                Some(tid) => {
                    let stmt = FEATURE_FLAGS_SQL
                        .for_dialect(self.backend.dialect())
                        .list_tenant;
                    self.backend
                        .fetch_all(stmt, &[DbValue::from(tid)])
                        .await
                        .map_err(|e| FlagError::Store(e.to_string()))?
                }
                None => {
                    let stmt = FEATURE_FLAGS_SQL
                        .for_dialect(self.backend.dialect())
                        .list_global;
                    self.backend
                        .fetch_all(stmt, &[])
                        .await
                        .map_err(|e| FlagError::Store(e.to_string()))?
                }
            };
            rows.iter().map(decode_flag_row).collect()
        })
    }

    fn delete_flag<'a>(
        &'a self,
        key: &'a str,
        tenant_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, FlagError>> {
        Box::pin(async move {
            super::store::validate_flag_tenant(tenant_id)?;
            let id = composite_id(tenant_id, key);
            let stmt = FEATURE_FLAGS_SQL.for_dialect(self.backend.dialect()).delete;
            let affected = self
                .backend
                .execute_params(stmt, &[DbValue::from(id)])
                .await
                .map_err(|e| FlagError::Store(e.to_string()))?;
            Ok(affected > 0)
        })
    }

    fn evaluate<'a>(
        &'a self,
        key: &'a str,
        ctx: &'a EvaluationContext,
    ) -> BoxFuture<'a, Result<bool, FlagError>> {
        Box::pin(async move {
            if let Some(tid) = ctx.tenant_id.as_deref()
                && let Some(flag) = self.get_flag(key, Some(tid)).await?
            {
                return Ok(evaluate_flag(&flag, ctx));
            }
            if let Some(flag) = self.get_flag(key, None).await? {
                return Ok(evaluate_flag(&flag, ctx));
            }
            Ok(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_id_is_disjoint_for_global_sentinel_and_colon_splits() {
        let global_id = composite_id(None, "billing");
        let sentinel_tenant_id = composite_id(Some("__global__"), "billing");
        assert_ne!(
            global_id, sentinel_tenant_id,
            "tenant named `__global__` must not collide with global flags"
        );
        assert_eq!(global_id, "g:billing");
        assert_eq!(sentinel_tenant_id, "t:10:__global__:billing");

        let left = composite_id(Some("a:b"), "c");
        let right = composite_id(Some("a"), "b:c");
        assert_ne!(
            left, right,
            "colon-containing tenant_id and key splits must not collide"
        );
        assert_eq!(left, "t:3:a:b:c");
        assert_eq!(right, "t:1:a:b:c");
    }

    #[tokio::test]
    async fn sqlite_feature_flags_schema_prevents_duplicate_global_flag_keys() {
        use rume_data::persistence::sqlite::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        let flags = SqlFeatureFlags::from_migrated(Arc::clone(&backend))
            .await
            .unwrap();

        let f1 = FeatureFlag::new("global_checkout", true);
        flags.upsert_flag(f1).await.unwrap();

        // Direct duplicate INSERT with a different `id` and `(NULL, 'global_checkout')`
        // must fail the unique index on `(COALESCE(tenant_id, ''), flag_key)` (`P2-15`).
        let dup_insert = backend
            .execute_params(
                "INSERT INTO rume_feature_flags (id, tenant_id, flag_key, enabled, rollout_pct) VALUES (?, NULL, ?, 1, 100)",
                &[DbValue::from("other-id"), DbValue::from("global_checkout")],
            )
            .await;
        assert!(
            dup_insert.is_err(),
            "schema unique index must reject duplicate global (NULL, flag_key) rows"
        );

        // Idempotent upsert via `SqlFeatureFlags::upsert_flag` still updates the single row cleanly.
        let f2 = FeatureFlag::new("global_checkout", false);
        flags.upsert_flag(f2).await.unwrap();
        let loaded = flags
            .get_flag("global_checkout", None)
            .await
            .unwrap()
            .unwrap();
        assert!(!loaded.enabled);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn empty_tenant_id_never_aliases_the_global_flag() {
        use crate::flags::store::InMemoryFeatureFlags;
        use rume_data::persistence::sqlite::SqliteBackend;

        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        let sql_flags = SqlFeatureFlags::from_migrated(Arc::clone(&backend))
            .await
            .unwrap();
        let memory_flags = InMemoryFeatureFlags::new();

        for store in [
            &sql_flags as &dyn FeatureFlagStore,
            &memory_flags as &dyn FeatureFlagStore,
        ] {
            store
                .upsert_flag(FeatureFlag::new("checkout", true))
                .await
                .unwrap();
            let err = store
                .upsert_flag(FeatureFlag {
                    tenant_id: Some(String::new()),
                    ..FeatureFlag::new("checkout", false)
                })
                .await;
            assert!(matches!(err, Err(FlagError::EmptyTenant)), "{err:?}");
            let global = store.get_flag("checkout", None).await.unwrap().unwrap();
            assert!(
                global.enabled,
                "an empty tenant must never mutate the global flag"
            );
        }
    }
}
