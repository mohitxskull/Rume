//! SQL-backed [`TenantStore`] implementation.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::tenant::error::TenantError;
use crate::tenant::model::Tenant;
use rume_data::persistence::DialectAssets;

use super::{BoxFuture, TenantStore};

/// Every tenant statement selected by dialect.
#[derive(Clone, Copy)]
struct TenantSql {
    find_by_id: &'static str,
    find_by_slug: &'static str,
    upsert: &'static str,
    deactivate: &'static str,
}

static TENANT_SQL: DialectAssets<TenantSql> = DialectAssets::new(
    TenantSql {
        find_by_id: crate::sql::PG_AUTH_TENANT_FIND_BY_ID,
        find_by_slug: crate::sql::PG_AUTH_TENANT_FIND_BY_SLUG,
        upsert: crate::sql::PG_AUTH_TENANT_UPSERT,
        deactivate: crate::sql::PG_AUTH_TENANT_DEACTIVATE,
    },
    TenantSql {
        find_by_id: crate::sql::MYSQL_AUTH_TENANT_FIND_BY_ID,
        find_by_slug: crate::sql::MYSQL_AUTH_TENANT_FIND_BY_SLUG,
        // Why: MySQL takes the locking update/insert path before this lookup;
        // the value keeps the set complete for every dialect.
        upsert: crate::sql::SQLITE_AUTH_TENANT_UPSERT,
        deactivate: crate::sql::MYSQL_AUTH_TENANT_DEACTIVATE,
    },
    TenantSql {
        find_by_id: crate::sql::SQLITE_AUTH_TENANT_FIND_BY_ID,
        find_by_slug: crate::sql::SQLITE_AUTH_TENANT_FIND_BY_SLUG,
        upsert: crate::sql::SQLITE_AUTH_TENANT_UPSERT,
        deactivate: crate::sql::SQLITE_AUTH_TENANT_DEACTIVATE,
    },
);

/// SQL-backed [`TenantStore`] using `rume-data` queries.
#[derive(Debug, Clone)]
pub struct SqlTenantStore<B: rume_data::persistence::DatabaseBackend> {
    backend: Arc<B>,
    clock: Arc<dyn rume_foundation::time::Clock>,
}

impl<B: rume_data::persistence::DatabaseBackend> SqlTenantStore<B> {
    /// Creates a new [`SqlTenantStore`] backed by `backend`.
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            clock: Arc::new(rume_foundation::time::SystemClock),
        }
    }

    /// Uses `clock` for the `created_at` stamp on upserts.
    pub fn with_clock(mut self, clock: Arc<dyn rume_foundation::time::Clock>) -> Self {
        self.clock = clock;
        self
    }

    fn row_to_tenant(row: rume_data::persistence::DbRow) -> Result<Tenant, TenantError> {
        let id: String = row
            .get("id")
            .map_err(|e| TenantError::Internal(format!("failed to decode tenant id: {e}")))?;
        let slug: String = row
            .get("slug")
            .map_err(|e| TenantError::Internal(format!("failed to decode tenant slug: {e}")))?;
        let metadata_json: Option<String> = row
            .get_opt("metadata_json")
            .map_err(|e| TenantError::Internal(format!("failed to decode metadata_json: {e}")))?;
        let metadata = match metadata_json.as_deref() {
            Some(raw) if !raw.is_empty() => serde_json::from_str(raw).map_err(|e| {
                TenantError::Internal(format!("failed to parse tenant metadata JSON: {e}"))
            })?,
            _ => BTreeMap::new(),
        };
        Ok(Tenant { id, slug, metadata })
    }
}

impl<B: rume_data::persistence::DatabaseBackend> TenantStore for SqlTenantStore<B> {
    fn find_by_id<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Tenant>, TenantError>> {
        Box::pin(async move {
            let sql = TENANT_SQL.for_dialect(self.backend.dialect()).find_by_id;
            let row = self
                .backend
                .fetch_optional(sql, &[rume_data::persistence::DbValue::from(id)])
                .await
                .map_err(|e| TenantError::Internal(e.to_string()))?;
            row.map(Self::row_to_tenant).transpose()
        })
    }

    fn find_by_slug<'a>(
        &'a self,
        slug: &'a str,
    ) -> BoxFuture<'a, Result<Option<Tenant>, TenantError>> {
        Box::pin(async move {
            let sql = TENANT_SQL.for_dialect(self.backend.dialect()).find_by_slug;
            let row = self
                .backend
                .fetch_optional(sql, &[rume_data::persistence::DbValue::from(slug)])
                .await
                .map_err(|e| TenantError::Internal(e.to_string()))?;
            row.map(Self::row_to_tenant).transpose()
        })
    }

    fn upsert<'a>(&'a self, tenant: &'a Tenant) -> BoxFuture<'a, Result<(), TenantError>> {
        Box::pin(async move {
            let metadata_json = serde_json::to_string(&tenant.metadata)
                .map_err(|e| TenantError::Internal(format!("failed to serialize metadata: {e}")))?;
            let created_at = self.clock.now().timestamp().max(0);

            fn map_tenant_upsert_error(
                err: rume_data::persistence::PersistenceError,
                slug: &str,
            ) -> TenantError {
                let msg = err.to_string();
                let lower = msg.to_ascii_lowercase();
                if lower.contains("1062")
                    || lower.contains("duplicate entry")
                    || lower.contains("uq_rume_tenants_slug")
                    || lower.contains("unique constraint")
                    || lower.contains("duplicate key")
                    || lower.contains("23505")
                {
                    if lower.contains("uq_rume_tenants_slug") || lower.contains("slug") {
                        TenantError::Conflict(format!(
                            "tenant slug '{slug}' already belongs to another tenant"
                        ))
                    } else {
                        TenantError::Conflict(format!("tenant id or slug '{slug}' already exists"))
                    }
                } else {
                    TenantError::Internal(msg)
                }
            }
            if self.backend.dialect() == rume_data::persistence::SqlDialect::MySql {
                use rume_data::persistence::DatabaseTransaction;

                // Why: MySQL `ON DUPLICATE KEY UPDATE` triggers on ANY unique index collision
                // (`P2-01`), while a pre-check `SELECT ... WHERE slug = ? FOR UPDATE` causes
                // InnoDB gap-lock deadlocks (1213) under `REPEATABLE READ` (`P3-02`). Lock the
                // primary key `id` first, run `UPDATE` or `INSERT`, and let `UNIQUE KEY
                // uq_rume_tenants_slug` enforce slug uniqueness atomically (mapping 1062 to
                // `TenantError::Conflict`).
                let tx = self
                    .backend
                    .begin_transaction()
                    .await
                    .map_err(|e| TenantError::Internal(e.to_string()))?;

                let existing = tx
                    .fetch_optional(
                        crate::sql::MYSQL_AUTH_TENANT_FIND_ID_FOR_UPDATE,
                        &[rume_data::persistence::DbValue::from(tenant.id.as_str())],
                    )
                    .await
                    .map_err(|e| TenantError::Internal(e.to_string()))?;

                if existing.is_some() {
                    tx.execute_params(
                        crate::sql::MYSQL_AUTH_TENANT_UPDATE,
                        &[
                            rume_data::persistence::DbValue::from(tenant.slug.as_str()),
                            rume_data::persistence::DbValue::from(metadata_json),
                            rume_data::persistence::DbValue::from(tenant.id.as_str()),
                        ],
                    )
                    .await
                    .map_err(|e| map_tenant_upsert_error(e, &tenant.slug))?;
                } else {
                    tx.execute_params(
                        crate::sql::MYSQL_AUTH_TENANT_INSERT,
                        &[
                            rume_data::persistence::DbValue::from(tenant.id.as_str()),
                            rume_data::persistence::DbValue::from(tenant.slug.as_str()),
                            rume_data::persistence::DbValue::from(metadata_json),
                            rume_data::persistence::DbValue::from(created_at),
                        ],
                    )
                    .await
                    .map_err(|e| map_tenant_upsert_error(e, &tenant.slug))?;
                }

                tx.commit()
                    .await
                    .map_err(|e| map_tenant_upsert_error(e, &tenant.slug))?;
                return Ok(());
            }

            let sql = TENANT_SQL.for_dialect(self.backend.dialect()).upsert;
            let params = [
                rume_data::persistence::DbValue::from(tenant.id.as_str()),
                rume_data::persistence::DbValue::from(tenant.slug.as_str()),
                rume_data::persistence::DbValue::from(metadata_json),
                rume_data::persistence::DbValue::from(created_at),
            ];
            self.backend
                .execute_params(sql, &params)
                .await
                .map_err(|e| map_tenant_upsert_error(e, &tenant.slug))?;
            Ok(())
        })
    }

    fn deactivate<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, TenantError>> {
        Box::pin(async move {
            let sql = TENANT_SQL.for_dialect(self.backend.dialect()).deactivate;
            let affected = self
                .backend
                .execute_params(sql, &[rume_data::persistence::DbValue::from(id)])
                .await
                .map_err(|e| TenantError::Internal(e.to_string()))?;
            Ok(affected > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upsert_stamps_created_at_from_the_injected_clock() {
        use rume_data::persistence::sqlite::SqliteBackend;
        use rume_data::persistence::{DatabaseBackend, DbValue};

        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        backend
            .execute(crate::sql::SQLITE_AUTH_SCHEMA)
            .await
            .unwrap();
        let clock = Arc::new(rume_foundation::time::TestClock::frozen_at(
            rume_foundation::time::now(),
        ));
        let now = clock.now().timestamp().max(0);
        let store = SqlTenantStore::new(Arc::clone(&backend)).with_clock(clock.clone());

        store.upsert(&Tenant::new("t1", "acme")).await.unwrap();

        let row = backend
            .fetch_optional(
                "SELECT created_at FROM rume_tenants WHERE id = ?",
                &[DbValue::from("t1")],
            )
            .await
            .unwrap()
            .expect("tenant row");
        let created_at: i64 = row.get("created_at").unwrap();
        assert_eq!(
            created_at, now,
            "created_at must come from the store clock, not the task-local"
        );
    }

    #[tokio::test]
    async fn sql_tenant_store_rejects_duplicate_slug_for_different_id_on_sqlite_and_mysql() {
        use rume_data::persistence::backend::BoxFuture as DbBoxFuture;
        use rume_data::persistence::sqlite::SqliteBackend;
        use rume_data::persistence::{
            DatabaseBackend, DatabaseTransaction, DbRow, DbValue, PersistenceError,
        };

        let make_tenant = |id: &str, slug: &str, tier: &str| {
            let mut t = Tenant::new(id, slug);
            t.metadata.insert("tier".to_string(), tier.to_string());
            t
        };

        // 1. SQLite: duplicate slug with different id must error and leave deactivated t1 inactive.
        let backend = Arc::new(SqliteBackend::in_memory().await.unwrap());
        backend
            .execute(crate::sql::SQLITE_AUTH_SCHEMA)
            .await
            .unwrap();
        let store = SqlTenantStore::new(Arc::clone(&backend));

        let t1 = make_tenant("t1", "acme", "enterprise");
        store.upsert(&t1).await.unwrap();
        assert!(store.deactivate("t1").await.unwrap());

        let t2 = make_tenant("t2", "acme", "free");
        assert!(
            store.upsert(&t2).await.is_err(),
            "duplicate slug for different id must fail"
        );
        assert_eq!(
            store.find_by_id("t1").await.unwrap(),
            None,
            "deactivated t1 must remain inactive after rejected duplicate-slug upsert"
        );

        // 2. MySQL dialect path (`P2-01`): verify transaction checks slug conflict and never
        //    falls through to `ON DUPLICATE KEY UPDATE` when another tenant owns `slug`.
        type FakeTenantRowMap =
            Arc<std::sync::Mutex<std::collections::HashMap<String, (String, String, bool)>>>;

        #[derive(Debug, Clone)]
        struct FakeMysqlState {
            rows: FakeTenantRowMap,
            executed_sql: Arc<std::sync::Mutex<Vec<String>>>,
        }

        #[derive(Debug, Clone)]
        struct FakeMysqlTx {
            state: FakeMysqlState,
        }

        impl DatabaseTransaction for FakeMysqlTx {
            fn dialect(&self) -> rume_data::persistence::SqlDialect {
                rume_data::persistence::SqlDialect::MySql
            }

            fn execute_params(
                &self,
                statement: &str,
                params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<u64, PersistenceError>> {
                let stmt = statement.to_string();
                let params = params.to_vec();
                Box::pin(async move {
                    self.state.executed_sql.lock().unwrap().push(stmt.clone());
                    let mut rows = self.state.rows.lock().unwrap();
                    if stmt == crate::sql::MYSQL_AUTH_TENANT_INSERT {
                        let (DbValue::Text(id), DbValue::Text(slug), DbValue::Text(meta)) =
                            (&params[0], &params[1], &params[2])
                        else {
                            return Err(PersistenceError::QueryFailed("bad insert params".into()));
                        };
                        if rows.iter().any(|(existing_id, (existing_slug, _, _))| {
                            existing_slug == slug && existing_id != id
                        }) {
                            return Err(PersistenceError::QueryFailed(format!(
                                "1062 (23000): Duplicate entry '{slug}' for key 'rume_tenants.uq_rume_tenants_slug'"
                            )));
                        }
                        rows.insert(id.clone(), (slug.clone(), meta.clone(), true));
                        Ok(1)
                    } else if stmt == crate::sql::MYSQL_AUTH_TENANT_UPDATE {
                        let (DbValue::Text(slug), DbValue::Text(meta), DbValue::Text(id)) =
                            (&params[0], &params[1], &params[2])
                        else {
                            return Err(PersistenceError::QueryFailed("bad update params".into()));
                        };
                        if rows.iter().any(|(existing_id, (existing_slug, _, _))| {
                            existing_slug == slug && existing_id != id
                        }) {
                            return Err(PersistenceError::QueryFailed(format!(
                                "1062 (23000): Duplicate entry '{slug}' for key 'rume_tenants.uq_rume_tenants_slug'"
                            )));
                        }
                        rows.insert(id.clone(), (slug.clone(), meta.clone(), true));
                        Ok(1)
                    } else {
                        Err(PersistenceError::QueryFailed(format!(
                            "unexpected SQL in MySQL upsert: {stmt}"
                        )))
                    }
                })
            }

            fn query_scalar_params(
                &self,
                _query: &str,
                _params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<Option<String>, PersistenceError>> {
                Box::pin(async { Ok(None) })
            }

            fn fetch_all(
                &self,
                _statement: &str,
                _params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn fetch_optional(
                &self,
                statement: &str,
                params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
                let stmt = statement.to_string();
                let params = params.to_vec();
                Box::pin(async move {
                    let rows = self.state.rows.lock().unwrap();
                    if stmt == crate::sql::MYSQL_AUTH_TENANT_FIND_ID_FOR_UPDATE {
                        let DbValue::Text(id) = &params[0] else {
                            return Ok(None);
                        };
                        let found = rows.get(id).map(|_| {
                            DbRow::new(vec!["id".to_string()], vec![DbValue::Text(id.clone())])
                        });
                        Ok(found)
                    } else {
                        Ok(None)
                    }
                })
            }

            fn commit(&self) -> DbBoxFuture<'_, Result<(), PersistenceError>> {
                Box::pin(async { Ok(()) })
            }

            fn rollback(&self) -> DbBoxFuture<'_, Result<(), PersistenceError>> {
                Box::pin(async { Ok(()) })
            }
        }

        #[derive(Debug)]
        struct FakeMysqlBackend {
            state: FakeMysqlState,
        }

        impl DatabaseBackend for FakeMysqlBackend {
            type Transaction = FakeMysqlTx;

            fn dialect(&self) -> rume_data::persistence::SqlDialect {
                rume_data::persistence::SqlDialect::MySql
            }

            fn ping(&self) -> DbBoxFuture<'_, Result<(), PersistenceError>> {
                Box::pin(async { Ok(()) })
            }

            fn execute_params(
                &self,
                _statement: &str,
                _params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<u64, PersistenceError>> {
                Box::pin(async {
                    Err(PersistenceError::QueryFailed(
                        "MySQL upsert must run inside a transaction".into(),
                    ))
                })
            }

            fn query_scalar_params(
                &self,
                _query: &str,
                _params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<Option<String>, PersistenceError>> {
                Box::pin(async { Ok(None) })
            }

            fn fetch_all(
                &self,
                _statement: &str,
                _params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn fetch_optional(
                &self,
                _statement: &str,
                _params: &[DbValue],
            ) -> DbBoxFuture<'_, Result<Option<DbRow>, PersistenceError>> {
                Box::pin(async { Ok(None) })
            }

            fn begin_transaction(
                &self,
            ) -> DbBoxFuture<'_, Result<Self::Transaction, PersistenceError>> {
                let tx = FakeMysqlTx {
                    state: self.state.clone(),
                };
                Box::pin(async move { Ok(tx) })
            }
        }

        let mut initial = std::collections::HashMap::new();
        initial.insert(
            "t1".to_string(),
            (
                "acme".to_string(),
                r#"{"tier":"enterprise"}"#.to_string(),
                false,
            ),
        );
        let state = FakeMysqlState {
            rows: Arc::new(std::sync::Mutex::new(initial)),
            executed_sql: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let mysql_store = SqlTenantStore::new(Arc::new(FakeMysqlBackend {
            state: state.clone(),
        }));

        // Upserting t2 with t1's slug must fail with Conflict and leave t1 deactivated & intact.
        let err = mysql_store
            .upsert(&make_tenant("t2", "acme", "free"))
            .await
            .expect_err("duplicate slug on MySQL must return Conflict");
        assert!(matches!(err, TenantError::Conflict(_)), "got {err:?}");
        {
            let rows = state.rows.lock().unwrap();
            let (slug, meta, active) = rows.get("t1").unwrap();
            assert_eq!(slug, "acme");
            assert_eq!(meta, r#"{"tier":"enterprise"}"#);
            assert!(!active, "deactivated t1 must remain inactive");
        }

        // Upserting t1 itself updates via UPDATE WHERE id = ?, and inserting t3 uses INSERT.
        mysql_store
            .upsert(&make_tenant("t1", "acme", "pro"))
            .await
            .unwrap();
        mysql_store
            .upsert(&Tenant::new("t3", "beta"))
            .await
            .unwrap();
        let sqls = state.executed_sql.lock().unwrap().clone();
        assert_eq!(
            sqls,
            vec![
                crate::sql::MYSQL_AUTH_TENANT_INSERT.to_string(),
                crate::sql::MYSQL_AUTH_TENANT_UPDATE.to_string(),
                crate::sql::MYSQL_AUTH_TENANT_INSERT.to_string(),
            ]
        );
    }
}
