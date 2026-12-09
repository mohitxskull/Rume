//! SQLite conformance for `ModelPath` route binding.

use std::sync::Arc;

use axum::Json;
use axum::extract::FromRef;
use axum::routing::get;
use rume::model::{DbValue, Model, ModelPath, TenantScope};
use rume::persistence::{DatabaseBackend, SqliteBackend};
use rume::testing::TestApp;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize, Model)]
#[model(table = "posts")]
struct Post {
    #[key]
    id: i64,
    title: String,
}

#[derive(Clone)]
struct AppState {
    backend: Arc<SqliteBackend>,
}

impl FromRef<AppState> for Arc<SqliteBackend> {
    fn from_ref(state: &AppState) -> Self {
        Arc::clone(&state.backend)
    }
}

async fn show(post: ModelPath<Post, SqliteBackend>) -> Json<Post> {
    Json(post.into_inner())
}

#[tokio::test]
async fn model_path_loads_rows_and_rejects_missing_or_invalid_keys() {
    let backend = Arc::new(SqliteBackend::in_memory().await.expect("sqlite"));
    backend
        .execute("CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
        .await
        .expect("schema");
    backend
        .execute_params(
            "INSERT INTO posts (id, title) VALUES (?, ?)",
            &[DbValue::Int(1), DbValue::Text("Hello".into())],
        )
        .await
        .expect("seed");

    let app = TestApp::new(
        axum::Router::new()
            .route("/posts/{id}", get(show))
            .with_state(AppState { backend }),
    );

    let post: Post = app.client().get("/posts/1").await.assert_ok().json();
    assert_eq!(
        post,
        Post {
            id: 1,
            title: "Hello".into()
        }
    );

    app.client().get("/posts/2").await.assert_not_found();
    app.client()
        .get("/posts/not-a-number")
        .await
        .assert_bad_request();
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "v5_plans", crate = "rume::model")]
struct Plan {
    #[key]
    id: i64,
    name: String,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "v5_orders", crate = "rume::model")]
struct Order {
    #[key]
    id: i64,
    #[tenant]
    tenant_id: String,
    #[belongs_to(column = "plan_id")]
    plan: rume::model::BelongsTo<Plan>,
    #[has_many(foreign_key = "order_id")]
    items: rume::model::HasMany<Item>,
    #[has_one(foreign_key = "order_id")]
    receipt: rume::model::HasOne<Receipt>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "v5_items", crate = "rume::model")]
struct Item {
    #[key]
    id: i64,
    order_id: i64,
    label: String,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "v5_receipts", crate = "rume::model")]
struct Receipt {
    #[key]
    id: i64,
    order_id: i64,
    total: i64,
}

#[tokio::test]
async fn eager_loads_attach_global_targets_to_tenant_scoped_parents() {
    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    for schema in [
        "CREATE TABLE v5_plans (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE v5_orders (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL, \
         plan_id INTEGER NOT NULL)",
        "CREATE TABLE v5_items (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, \
         label TEXT NOT NULL)",
        "CREATE TABLE v5_receipts (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL, \
         total INTEGER NOT NULL)",
    ] {
        backend.execute(schema).await.expect("schema");
    }

    Plan::create()
        .id(1_i64)
        .name("shared".to_string())
        .execute(&backend)
        .await
        .expect("insert plan");
    for tenant in ["acme", "globex"] {
        let scope = TenantScope::<Order>::new(tenant).expect("scope");
        Order::create()
            .for_tenant(&scope)
            .id(if tenant == "acme" { 1_i64 } else { 2 })
            .set_column("plan_id", 1_i64)
            .execute(&backend)
            .await
            .expect("insert order");
    }
    for (id, order_id, label) in [(10_i64, 1_i64, "a"), (11, 1, "b"), (12, 2, "c")] {
        Item::create()
            .id(id)
            .order_id(order_id)
            .label(label.to_string())
            .execute(&backend)
            .await
            .expect("insert item");
    }
    Receipt::create()
        .id(20_i64)
        .order_id(1_i64)
        .total(99_i64)
        .execute(&backend)
        .await
        .expect("insert receipt");

    let acme = TenantScope::<Order>::new("acme").expect("scope");
    let orders = Order::query()
        .for_tenant(&acme)
        .expect("tenant query")
        .with(Order::eager_plan())
        .with(Order::eager_items())
        .with(Order::eager_receipt())
        .order_by(Order::id.asc())
        .get(&backend)
        .await
        .expect("eager orders");

    assert_eq!(orders.len(), 1);
    // Regression: a tenant-scoped parent referencing a global target used to
    // group children under `None` but look them up under `Some(tenant)`, so
    // every eager load silently attached nothing.
    orders[0]
        .plan
        .with_loaded(|plan| assert_eq!(plan.expect("global plan").id, 1));
    orders[0].items.with_loaded(|items| {
        assert_eq!(items.len(), 2, "global has-many target");
        let mut ids: Vec<i64> = items.iter().map(|item| item.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![10, 11], "the parent must own exactly its items");
    });
    orders[0]
        .receipt
        .with_loaded(|receipt| assert_eq!(receipt.expect("global has-one target").id, 20));
}
