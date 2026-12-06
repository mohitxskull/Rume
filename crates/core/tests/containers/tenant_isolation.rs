//! Live `SchemaPerTenant` isolation checks (T-ADD-13).
//!
//! Owned by a single task so parallel work never edits the same container file.

#![cfg(feature = "postgres")]

use rume::persistence::postgres::PostgresBackend;
use rume::persistence::{
    DatabaseBackend, DatabaseTransaction, DbValue, TenantIsolationStrategy, TenantPoolRouter,
};

use crate::common;

/// Reads every note id visible to `tenant` through the router.
async fn visible_note_ids(router: &TenantPoolRouter<PostgresBackend>, tenant: &str) -> Vec<String> {
    router
        .tenant_transaction(tenant, |tx| async move {
            let rows = tx
                .fetch_all("SELECT id FROM notes ORDER BY id", &[])
                .await?;
            let mut ids = Vec::with_capacity(rows.len());
            for row in rows {
                match row.get_value("id")? {
                    DbValue::Text(id) => ids.push(id.clone()),
                    other => panic!("unexpected id value: {other:?}"),
                }
            }
            Ok(ids)
        })
        .await
        .expect("tenant-scoped read must succeed")
}

#[tokio::test]
async fn schema_per_tenant_router_isolates_rows_between_tenants() {
    let (_db_name, pool) = common::containers::create_isolated_postgres_pool(4).await;
    let backend = pool.backend();

    // Identical table shape in two tenant schemas.
    for schema in ["tenant_alpha", "tenant_beta"] {
        backend
            .execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .expect("create tenant schema");
        backend
            .execute(&format!(
                "CREATE TABLE {schema}.notes (id TEXT PRIMARY KEY, body TEXT NOT NULL)"
            ))
            .await
            .expect("create tenant table");
    }

    let router = TenantPoolRouter::new_schema_per_tenant(pool.clone(), "tenant_");
    assert_eq!(
        router.strategy(),
        &TenantIsolationStrategy::SchemaPerTenant {
            schema_prefix: "tenant_".to_string(),
        }
    );

    // Insert one row per tenant through the router; the table name is unqualified,
    // so it resolves against the transaction-local tenant `search_path`.
    for (tenant, id, body) in [
        ("alpha", "alpha-note", "alpha-only"),
        ("beta", "beta-note", "beta-only"),
    ] {
        let id = id.to_string();
        let body = body.to_string();
        router
            .tenant_transaction(tenant, move |tx| async move {
                tx.execute_params(
                    "INSERT INTO notes (id, body) VALUES ($1, $2)",
                    &[DbValue::Text(id), DbValue::Text(body)],
                )
                .await?;
                Ok(())
            })
            .await
            .expect("tenant-scoped insert must succeed");
    }

    // Each tenant sees exactly its own row...
    assert_eq!(
        visible_note_ids(&router, "alpha").await,
        vec!["alpha-note".to_string()]
    );
    assert_eq!(
        visible_note_ids(&router, "beta").await,
        vec!["beta-note".to_string()]
    );

    // ...and cannot read the other tenant's row even by primary key.
    for (tenant, own, other) in [
        ("alpha", "alpha-note", "beta-note"),
        ("beta", "beta-note", "alpha-note"),
    ] {
        let seen = router
            .tenant_transaction(tenant, move |tx| async move {
                tx.query_scalar_params(
                    "SELECT body FROM notes WHERE id = $1",
                    &[DbValue::from(other)],
                )
                .await
            })
            .await
            .expect("tenant-scoped lookup must succeed");
        assert_eq!(
            seen, None,
            "tenant {tenant} must not see another tenant's row"
        );

        let own_seen = router
            .tenant_transaction(tenant, move |tx| async move {
                tx.query_scalar_params(
                    "SELECT body FROM notes WHERE id = $1",
                    &[DbValue::from(own)],
                )
                .await
            })
            .await
            .expect("tenant-scoped lookup must succeed");
        assert!(own_seen.is_some(), "tenant {tenant} must see its own row");
    }

    // Both rows really exist in their own schemas (isolation, not lost writes).
    assert_eq!(
        backend
            .query_scalar("SELECT COUNT(*)::TEXT FROM tenant_alpha.notes")
            .await
            .expect("count alpha rows"),
        Some("1".to_string())
    );
    assert_eq!(
        backend
            .query_scalar("SELECT COUNT(*)::TEXT FROM tenant_beta.notes")
            .await
            .expect("count beta rows"),
        Some("1".to_string())
    );

    for schema in ["tenant_alpha", "tenant_beta"] {
        backend
            .execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .expect("drop tenant schema");
    }
    pool.close_async().await;
}
