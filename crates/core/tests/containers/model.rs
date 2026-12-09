//! Live PostgreSQL/MySQL conformance for the typed model layer.
//!
//! Exercises hydration, filters, aggregates, writes, and eager loading against
//! real servers so dialect differences (placeholders, `RETURNING`, types) are
//! caught outside SQLite.

#![cfg(feature = "model")]

use rume::model::{DatabaseBackend, DbValue, Model, TenantScope};
use rume::persistence::{DatabaseTransaction, SqlDialect};

#[derive(Debug, PartialEq, Model)]
#[model(table = "conformance_authors", crate = "rume::model")]
struct Author {
    #[key]
    id: i64,
    name: String,
    #[has_many(foreign_key = "author_id")]
    posts: rume::model::HasMany<Post>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "conformance_posts", crate = "rume::model")]
struct Post {
    #[key]
    id: i64,
    title: String,
    views: i64,
    #[belongs_to(column = "author_id")]
    author: rume::model::BelongsTo<Author>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "conformance_items", crate = "rume::model")]
struct Item {
    #[key]
    id: i64,
    #[tenant]
    tenant_id: String,
    label: Option<String>,
    active: bool,
    score: f64,
    metadata: String,
}

/// Finds an item by key without a tenant scope (the test owns the isolation decision).
async fn find_item<B>(backend: &B, id: i64) -> Option<Item>
where
    B: DatabaseBackend + ?Sized,
{
    Item::query()
        .unscoped()
        .filter(Item::id.eq(id))
        .first(backend)
        .await
        .expect("find item")
}

async fn exercise<B>(backend: &B)
where
    B: DatabaseBackend + ?Sized,
{
    backend
        .execute("CREATE TABLE conformance_authors (id BIGINT PRIMARY KEY, name TEXT NOT NULL)")
        .await
        .expect("authors schema");
    backend
        .execute(
            "CREATE TABLE conformance_posts (id BIGINT PRIMARY KEY, title TEXT NOT NULL, views BIGINT NOT NULL, author_id BIGINT NOT NULL)",
        )
        .await
        .expect("posts schema");

    for (id, name) in [(1_i64, "ada"), (2, "grace")] {
        Author::create()
            .id(id)
            .name(name.to_string())
            .execute(backend)
            .await
            .expect("insert author");
    }
    for (id, title, views, author_id) in [
        (10_i64, "one", 5_i64, 1_i64),
        (11, "two", 50, 1),
        (12, "three", 500, 2),
    ] {
        Post::create()
            .id(id)
            .title(title.to_string())
            .views(views)
            .set_column("author_id", author_id)
            .execute(backend)
            .await
            .expect("insert post");
    }

    assert_eq!(
        Author::query()
            .order_by(Author::id.asc())
            .count(backend)
            .await
            .expect("count authors"),
        2
    );
    assert_eq!(
        Post::query()
            .filter(Post::views.ge(50_i64))
            .count(backend)
            .await
            .expect("count posts"),
        2
    );

    let authors = Author::query()
        .order_by(Author::id.asc())
        .get(backend)
        .await
        .expect("authors");
    assert_eq!(authors.len(), 2);
    assert_eq!(authors[0].name, "ada");
    assert_eq!(
        authors[0].column_value("id"),
        Some(DbValue::Int(1)),
        "column_value must read live rows"
    );

    let authors = Author::query()
        .with(Author::eager_posts())
        .order_by(Author::id.asc())
        .get(backend)
        .await
        .expect("eager authors");
    authors[0]
        .posts
        .with_loaded(|posts| assert_eq!(posts.len(), 2));
    authors[1]
        .posts
        .with_loaded(|posts| assert_eq!(posts.len(), 1));

    let posts = Post::query()
        .with(Post::eager_author())
        .order_by(Post::id.asc())
        .get(backend)
        .await
        .expect("eager posts");
    posts[0]
        .author
        .with_loaded(|author| assert_eq!(author.expect("author").id, 1));
    posts[2]
        .author
        .with_loaded(|author| assert_eq!(author.expect("author").id, 2));

    // ── Typed columns: NULL, bool, float, JSON payload, tenant scope ────────
    let items_ddl = match backend.dialect() {
        SqlDialect::Postgres => {
            "CREATE TABLE conformance_items (id BIGINT PRIMARY KEY, tenant_id TEXT NOT NULL, \
             label TEXT, active BOOLEAN NOT NULL, score DOUBLE PRECISION NOT NULL, \
             metadata TEXT NOT NULL)"
        }
        SqlDialect::MySql => {
            "CREATE TABLE conformance_items (id BIGINT PRIMARY KEY, \
             tenant_id VARCHAR(64) NOT NULL, label TEXT, active BOOLEAN NOT NULL, \
             score DOUBLE NOT NULL, metadata TEXT NOT NULL)"
        }
        SqlDialect::Sqlite => {
            "CREATE TABLE conformance_items (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL, \
             label TEXT, active INTEGER NOT NULL, score REAL NOT NULL, metadata TEXT NOT NULL)"
        }
    };
    backend.execute(items_ddl).await.expect("items schema");

    let items = [
        (1_i64, "tenant-a", Some("alpha"), true, 1.5_f64),
        (2, "tenant-a", None, false, 2.5),
        (3, "tenant-b", Some("gamma"), true, 3.5),
    ];
    for (id, tenant, label, active, score) in items {
        Item::create()
            .id(id)
            .tenant_id(tenant.to_string())
            .label(label.map(str::to_string))
            .active(active)
            .score(score)
            .metadata(format!(r#"{{"id":{id}}}"#))
            .execute(backend)
            .await
            .expect("insert item");
    }

    // NULL predicates.
    assert_eq!(
        Item::query()
            .unscoped()
            .filter(Item::label.is_null())
            .count(backend)
            .await
            .expect("count null labels"),
        1
    );
    assert_eq!(
        Item::query()
            .unscoped()
            .filter(Item::label.is_not_null())
            .count(backend)
            .await
            .expect("count non-null labels"),
        2
    );

    // IN list and bool/float comparisons.
    let in_list: Vec<i64> = Item::query()
        .unscoped()
        .filter(Item::id.is_in([1_i64, 3]))
        .order_by(Item::id.asc())
        .get(backend)
        .await
        .expect("IN list")
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(in_list, vec![1, 3]);
    assert_eq!(
        Item::query()
            .unscoped()
            .filter(Item::active.eq(true))
            .count(backend)
            .await
            .expect("count active"),
        2
    );
    assert_eq!(
        Item::query()
            .unscoped()
            .filter(Item::score.ge(2.5_f64))
            .count(backend)
            .await
            .expect("count by score"),
        2
    );

    // Pagination keeps the requested slice in a stable order.
    let page: Vec<i64> = Item::query()
        .unscoped()
        .order_by(Item::id.asc())
        .limit(2)
        .offset(1)
        .get(backend)
        .await
        .expect("paginated items")
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(page, vec![2, 3]);

    // Tenant scope: only the scoped tenant is visible, and an unknown tenant
    // sees nothing.
    let tenant_a = TenantScope::<Item>::new("tenant-a").expect("tenant scope");
    let scoped: Vec<i64> = Item::query()
        .for_tenant(&tenant_a)
        .expect("tenant scope")
        .order_by(Item::id.asc())
        .get(backend)
        .await
        .expect("tenant-scoped items")
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(scoped, vec![1, 2]);
    let tenant_c = TenantScope::<Item>::new("tenant-c").expect("tenant scope");
    assert_eq!(
        Item::query()
            .for_tenant(&tenant_c)
            .expect("tenant scope")
            .count(backend)
            .await
            .expect("unknown tenant count"),
        0
    );

    // Values round-trip through the driver, including bool, float, and JSON text.
    let item = find_item(backend, 1).await.expect("item exists");
    assert!(item.active);
    assert_eq!(item.score, 1.5);
    assert_eq!(item.label.as_deref(), Some("alpha"));
    let metadata: serde_json::Value =
        serde_json::from_str(&item.metadata).expect("metadata is JSON");
    assert_eq!(metadata["id"], 1);
    assert!(find_item(backend, 2).await.unwrap().label.is_none());

    // Delete is observable through the typed query layer.
    backend
        .execute("DELETE FROM conformance_items WHERE id = 3")
        .await
        .expect("delete item");
    assert!(find_item(backend, 3).await.is_none());

    // Transaction rollback discards a write; commit persists it. Raw SQL keeps
    // this generic over the backend's associated transaction type.
    let placeholders = match backend.dialect() {
        SqlDialect::Postgres => "$1, $2, $3, $4, $5, $6",
        SqlDialect::MySql | SqlDialect::Sqlite => "?, ?, ?, ?, ?, ?",
    };
    let insert_sql = format!(
        "INSERT INTO conformance_items (id, tenant_id, label, active, score, metadata) \
         VALUES ({placeholders})"
    );
    let tx_params = |id: i64| {
        [
            DbValue::Int(id),
            DbValue::Text("tenant-a".into()),
            DbValue::Null,
            DbValue::Bool(false),
            DbValue::Float(0.0),
            DbValue::Text("{}".into()),
        ]
    };

    let tx = backend
        .begin_transaction()
        .await
        .expect("begin rollback tx");
    tx.execute_params(&insert_sql, &tx_params(100))
        .await
        .expect("insert in rollback tx");
    tx.rollback().await.expect("rollback");
    assert!(
        find_item(backend, 100).await.is_none(),
        "rolled-back insert must not persist"
    );

    let tx = backend.begin_transaction().await.expect("begin commit tx");
    tx.execute_params(&insert_sql, &tx_params(101))
        .await
        .expect("insert in commit tx");
    tx.commit().await.expect("commit");
    assert!(
        find_item(backend, 101).await.is_some(),
        "committed insert must persist"
    );

    let updated = authors[0]
        .update()
        .name("ADA".to_string())
        .execute(backend)
        .await
        .expect("update author");
    assert_eq!(updated.name, "ADA");
    assert_eq!(
        Author::find(backend, 1_i64)
            .await
            .expect("find author")
            .expect("author exists")
            .name,
        "ADA"
    );
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_model_conformance() {
    let (_db, pool) = crate::common::containers::create_isolated_postgres_pool(4).await;
    exercise(pool.backend()).await;
    pool.close_async().await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_model_conformance() {
    let (_db, config) = crate::common::containers::create_isolated_mysql_db().await;
    let backend = rume::persistence::MysqlBackend::new(&config).expect("mysql backend");
    exercise(&backend).await;
}
