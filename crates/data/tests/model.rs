#![cfg(feature = "model")]

use rume_data::model::{
    BelongsTo, Column, Condition, DatabaseBackend, DbRow, DbValue, FromRow, HasMany, HasOne, Model,
    ModelCreate, ModelFuture, ModelUpdate, PersistenceError, SqlDialect, TenantScope,
};

#[derive(Debug, PartialEq)]
struct Post {
    id: i64,
    title: String,
    views: i64,
    published_at: Option<String>,
}

impl FromRow for Post {
    fn from_row(row: &DbRow) -> Result<Self, PersistenceError> {
        Ok(Self {
            id: row.get("id")?,
            title: row.get("title")?,
            views: row.get("views")?,
            published_at: row.get("published_at")?,
        })
    }
}

impl Model for Post {
    const TABLE: &'static str = "posts";
    const COLUMNS: &'static [&'static str] = &["id", "title", "views", "published_at"];
    const PRIMARY_KEY: &'static str = "id";
    type Key = i64;

    fn find_by_key<'a, B>(
        backend: &'a B,
        key: Self::Key,
    ) -> rume_data::model::ModelFuture<'a, Result<Option<Self>, PersistenceError>>
    where
        B: rume_data::model::DatabaseBackend + ?Sized,
    {
        Box::pin(async move { Post::query().filter(Post::id.eq(key)).first(backend).await })
    }
}

#[allow(non_upper_case_globals)]
impl Post {
    const id: Column<i64> = Column::new("posts", "id");
    const title: Column<String> = Column::new("posts", "title");
    const views: Column<i64> = Column::new("posts", "views");
    const published_at: Column<Option<String>> = Column::new("posts", "published_at");
}

#[derive(Debug, PartialEq)]
struct TenantPost {
    id: i64,
    tenant_id: String,
    title: String,
}

impl FromRow for TenantPost {
    fn from_row(row: &DbRow) -> Result<Self, PersistenceError> {
        Ok(Self {
            id: row.get("id")?,
            tenant_id: row.get("tenant_id")?,
            title: row.get("title")?,
        })
    }
}

impl Model for TenantPost {
    const TABLE: &'static str = "tenant_posts";
    const COLUMNS: &'static [&'static str] = &["id", "tenant_id", "title"];
    const PRIMARY_KEY: &'static str = "id";
    const TENANT_COLUMN: Option<&'static str> = Some("tenant_id");
    type Key = i64;

    fn tenant_condition(tenant_id: &str) -> Option<Condition> {
        Some(TenantPost::tenant_id.eq(tenant_id.to_string()))
    }

    fn find_by_key<'a, B>(
        backend: &'a B,
        key: Self::Key,
    ) -> ModelFuture<'a, Result<Option<Self>, PersistenceError>>
    where
        B: DatabaseBackend + ?Sized,
    {
        Box::pin(async move {
            TenantPost::query()
                .filter(TenantPost::id.eq(key))
                .unscoped()
                .first(backend)
                .await
        })
    }
}

#[allow(non_upper_case_globals)]
impl TenantPost {
    const id: Column<i64> = Column::new("tenant_posts", "id");
    const tenant_id: Column<String> = Column::new("tenant_posts", "tenant_id");
    const title: Column<String> = Column::new("tenant_posts", "title");
}

fn sample_query() -> rume_data::model::ModelQuery<Post> {
    Post::query()
        .filter(Post::views.gt(100) & Post::published_at.is_not_null())
        .filter(!Post::title.is_in(["draft".to_string(), "spam".to_string()]))
        .order_by(Post::published_at.desc())
        .order_by(Post::id.asc())
        .limit(10)
}

/// Collapses insignificant whitespace so formatting changes do not fail the
/// semantic SQL snapshot.
fn n(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Asserts the rendered placeholders line up one-to-one with the bound params.
fn assert_placeholders(sql: &str, params: &[DbValue], dialect: SqlDialect) {
    match dialect {
        SqlDialect::Postgres => {
            for i in 1..=params.len() {
                assert!(sql.contains(&format!("${i}")), "missing ${i} in {sql}");
            }
        }
        _ => assert_eq!(
            sql.matches('?').count(),
            params.len(),
            "placeholder/param mismatch in {sql}"
        ),
    }
}

#[test]
fn query_sql_snapshots_for_sqlite_postgres_and_mysql() {
    let query = sample_query();

    // sea-query normalizes grouping: `AND` chains are flat, and `NOT` applies
    // directly to the `IN` predicate (equivalent to the old explicit parens).
    let sqlite = query.build(SqlDialect::Sqlite).expect("sqlite SQL");
    assert_eq!(
        n(&sqlite.sql),
        n(
            "SELECT \"id\", \"title\", \"views\", \"published_at\" FROM \"posts\" \
         WHERE \"posts\".\"views\" > ? AND \"posts\".\"published_at\" IS NOT NULL \
         AND (NOT \"posts\".\"title\" IN (?, ?)) \
         ORDER BY \"posts\".\"published_at\" DESC, \"posts\".\"id\" ASC LIMIT ?"
        )
    );
    assert_eq!(
        sqlite.params,
        vec![
            DbValue::Int(100),
            DbValue::Text("draft".into()),
            DbValue::Text("spam".into()),
            DbValue::Int(10),
        ]
    );

    let postgres = query.build(SqlDialect::Postgres).expect("postgres SQL");
    assert_eq!(
        n(&postgres.sql),
        n(
            "SELECT \"id\", \"title\", \"views\", \"published_at\" FROM \"posts\" \
         WHERE \"posts\".\"views\" > $1 AND \"posts\".\"published_at\" IS NOT NULL \
         AND (NOT \"posts\".\"title\" IN ($2, $3)) \
         ORDER BY \"posts\".\"published_at\" DESC, \"posts\".\"id\" ASC LIMIT $4"
        )
    );
    assert_eq!(postgres.params, sqlite.params);
    assert_placeholders(&sqlite.sql, &sqlite.params, SqlDialect::Sqlite);
    assert_placeholders(&postgres.sql, &postgres.params, SqlDialect::Postgres);

    let mysql = query.build(SqlDialect::MySql).expect("mysql SQL");
    assert_eq!(
        n(&mysql.sql),
        n(
            "SELECT `id`, `title`, `views`, `published_at` FROM `posts` \
         WHERE `posts`.`views` > ? AND `posts`.`published_at` IS NOT NULL \
         AND (NOT `posts`.`title` IN (?, ?)) \
         ORDER BY `posts`.`published_at` DESC, `posts`.`id` ASC LIMIT ?"
        )
    );
    assert_eq!(mysql.params, sqlite.params);
    assert_placeholders(&mysql.sql, &mysql.params, SqlDialect::MySql);

    let paged = Post::query()
        .order_by(Post::id.asc())
        .limit(2)
        .offset(4)
        .build(SqlDialect::Sqlite)
        .expect("paged SQL");
    assert_eq!(
        n(&paged.sql),
        n(
            "SELECT \"id\", \"title\", \"views\", \"published_at\" FROM \"posts\" \
         ORDER BY \"posts\".\"id\" ASC LIMIT ? OFFSET ?"
        )
    );
    assert_eq!(paged.params, vec![DbValue::Int(2), DbValue::Int(4)]);

    assert!(
        Post::query().offset(1).build(SqlDialect::Sqlite).is_err(),
        "OFFSET without LIMIT must fail closed"
    );
}

#[test]
fn write_sql_snapshots_for_sqlite_postgres_and_mysql() {
    let insert = ModelCreate::<Post>::new(["id", "title", "views"])
        .set("id", 7_i64)
        .set("title", "hello")
        .set("views", 3_i64);

    assert_eq!(
        n(&insert.build_insert(SqlDialect::Sqlite).expect("sqlite").sql),
        n("INSERT INTO \"posts\" (\"id\", \"title\", \"views\") VALUES (?, ?, ?)")
    );
    assert_eq!(
        n(&insert
            .build_insert(SqlDialect::Postgres)
            .expect("postgres")
            .sql),
        n("INSERT INTO \"posts\" (\"id\", \"title\", \"views\") VALUES ($1, $2, $3)")
    );
    assert_eq!(
        n(&insert.build_insert(SqlDialect::MySql).expect("mysql").sql),
        n("INSERT INTO `posts` (`id`, `title`, `views`) VALUES (?, ?, ?)")
    );

    // NULL stays a bound parameter, exactly as the old string builder emitted.
    let null_insert = ModelCreate::<Post>::new([]).set("published_at", DbValue::Null);
    let built = null_insert.build_insert(SqlDialect::Sqlite).expect("null");
    assert_eq!(
        n(&built.sql),
        n("INSERT INTO \"posts\" (\"published_at\") VALUES (?)")
    );
    assert_eq!(built.params, vec![DbValue::Null]);

    let scope = TenantScope::<TenantPost>::new("acme").expect("scope");
    let update = ModelUpdate::<TenantPost>::new("id", 1_i64)
        .set("title", "updated")
        .for_tenant(&scope)
        .expect("tenant scope");

    assert_eq!(
        n(&update.build_update(SqlDialect::Sqlite).expect("sqlite").sql),
        n(
            "UPDATE \"tenant_posts\" SET \"title\" = ? WHERE \"id\" = ? AND \"tenant_posts\".\"tenant_id\" = ?"
        )
    );
    assert_eq!(
        n(&update
            .build_update(SqlDialect::Postgres)
            .expect("postgres")
            .sql),
        n(
            "UPDATE \"tenant_posts\" SET \"title\" = $1 WHERE \"id\" = $2 AND \"tenant_posts\".\"tenant_id\" = $3"
        )
    );
    assert_eq!(
        n(&update.build_update(SqlDialect::MySql).expect("mysql").sql),
        n(
            "UPDATE `tenant_posts` SET `title` = ? WHERE `id` = ? AND `tenant_posts`.`tenant_id` = ?"
        )
    );
}

#[test]
fn empty_in_lists_render_valid_boolean_predicates() {
    let none: [i64; 0] = [];
    let excluded = Post::query()
        .filter(Post::id.is_in(none))
        .build(SqlDialect::Sqlite)
        .expect("empty IN");
    assert!(excluded.sql.ends_with("WHERE 1 = 0"));
    assert!(excluded.params.is_empty());

    let none: [i64; 0] = [];
    let included = Post::query()
        .filter(Post::id.is_not_in(none))
        .build(SqlDialect::Sqlite)
        .expect("empty NOT IN");
    assert!(included.sql.ends_with("WHERE 1 = 1"));
    assert!(included.params.is_empty());
}

#[test]
fn condition_from_another_table_fails_closed() {
    let other: Column<i64> = Column::new("comments", "id");
    let err = Post::query()
        .filter(other.eq(1))
        .build(SqlDialect::Sqlite)
        .expect_err("cross-table condition must be rejected");
    assert!(matches!(err, PersistenceError::QueryFailed(_)));
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    async fn seeded_backend() -> SqliteBackend {
        let backend = SqliteBackend::in_memory().await.expect("sqlite in-memory");
        backend
            .execute(
                "CREATE TABLE posts (\
                    id INTEGER PRIMARY KEY, \
                    title TEXT NOT NULL, \
                    views INTEGER NOT NULL, \
                    published_at TEXT\
                )",
            )
            .await
            .expect("create posts");

        let rows = [
            (1_i64, "First", 5_i64, None::<String>),
            (2, "Second", 20, Some("2024-01-01".to_string())),
            (3, "Third", 30, Some("2024-02-01".to_string())),
            (4, "Fourth", 10, Some("2024-03-01".to_string())),
        ];
        for (id, title, views, published_at) in rows {
            backend
                .execute_params(
                    "INSERT INTO posts (id, title, views, published_at) VALUES (?, ?, ?, ?)",
                    &[
                        DbValue::Int(id),
                        DbValue::Text(title.to_string()),
                        DbValue::Int(views),
                        DbValue::from(published_at),
                    ],
                )
                .await
                .expect("insert post");
        }
        backend
    }

    #[tokio::test]
    async fn sqlite_round_trip_filters_orders_limits_finds_and_counts() {
        let backend = seeded_backend().await;

        let posts = Post::query()
            .filter(Post::views.gt(10) & Post::published_at.is_not_null())
            .order_by(Post::views.desc())
            .limit(2)
            .get(&backend)
            .await
            .expect("filtered posts");
        assert_eq!(
            posts.iter().map(|post| post.id).collect::<Vec<_>>(),
            vec![3, 2]
        );

        let found = Post::query()
            .filter(Post::id.eq(2))
            .first(&backend)
            .await
            .expect("find post")
            .expect("post exists");
        assert_eq!(found.title, "Second");
        assert_eq!(found.views, 20);

        let missing = Post::query()
            .filter(Post::id.eq(99))
            .first(&backend)
            .await
            .expect("find missing post");
        assert!(missing.is_none());

        let count = Post::query()
            .filter(Post::views.ge(10))
            .count(&backend)
            .await
            .expect("count posts");
        assert_eq!(count, 3);

        assert!(
            Post::query()
                .filter(Post::id.eq(1))
                .exists(&backend)
                .await
                .expect("exists")
        );
        assert!(
            !Post::query()
                .filter(Post::id.eq(99))
                .exists(&backend)
                .await
                .expect("missing")
        );

        let sum: Option<i64> = Post::query()
            .aggregate(&backend, Post::views.sum())
            .await
            .expect("sum");
        assert_eq!(sum, Some(65));

        let avg: Option<f64> = Post::query()
            .aggregate(&backend, Post::views.avg())
            .await
            .expect("avg");
        assert!((avg.expect("avg") - 16.25).abs() < f64::EPSILON);

        let max: Option<i64> = Post::query()
            .filter(Post::published_at.is_not_null())
            .aggregate(&backend, Post::views.max())
            .await
            .expect("max");
        assert_eq!(max, Some(30));

        let page = Post::query()
            .order_by(Post::id.asc())
            .paginate(&backend, rume_data::model::OffsetPageRequest::new(2, 2))
            .await
            .expect("page");
        assert_eq!(page.total, 4);
        assert_eq!(page.page, 2);
        assert_eq!(page.per_page, 2);
        assert_eq!(page.total_pages, 2);
        assert!(page.has_prev);
        assert!(!page.has_next);
        assert_eq!(
            page.items.iter().map(|post| post.id).collect::<Vec<_>>(),
            vec![3, 4]
        );

        let in_list = Post::query()
            .filter(Post::id.is_in([1_i64, 4]))
            .order_by(Post::id.asc())
            .get(&backend)
            .await
            .expect("IN posts");
        assert_eq!(
            in_list.iter().map(|post| post.id).collect::<Vec<_>>(),
            vec![1, 4]
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn write_builders_round_trip_on_sqlite() {
        use rume_data::model::{ModelCreate, ModelUpdate};
        use rume_data::persistence::{DatabaseBackend, SqliteBackend};

        let backend = SqliteBackend::in_memory().await.expect("sqlite");
        backend
            .execute(
                "CREATE TABLE posts (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, \
                 views INTEGER NOT NULL DEFAULT 0, published_at TEXT)",
            )
            .await
            .expect("schema");

        let created = ModelCreate::<Post>::new(["title"])
            .set("title", "Hello")
            .execute(&backend)
            .await
            .expect("insert");
        assert_eq!(created.id, 1);
        assert_eq!(created.title, "Hello");
        assert_eq!(created.views, 0);
        assert_eq!(created.published_at, None);

        let missing = ModelCreate::<Post>::new(["title"])
            .execute(&backend)
            .await
            .expect_err("missing required column");
        assert!(
            missing.to_string().contains("missing required column"),
            "{missing}"
        );

        let unknown = ModelCreate::<Post>::new(["title"]).set("nope", "x");
        assert!(unknown.build_insert(SqlDialect::Sqlite).is_err());

        let updated = ModelUpdate::<Post>::new("id", created.id)
            .set("title", "Updated")
            .execute(&backend)
            .await
            .expect("update");
        assert_eq!(updated.title, "Updated");

        // Reloading after an update keyed by a non-primary column must find the
        // row through that column, not the primary key.
        let by_title = ModelUpdate::<Post>::new("title", "Updated")
            .set("views", 10_i64)
            .execute(&backend)
            .await
            .expect("update by title");
        assert_eq!(by_title.id, created.id);
        assert_eq!(by_title.views, 10);

        let fetched = Post::find_by_key(&backend, created.id)
            .await
            .expect("fetch")
            .expect("exists");
        assert_eq!(fetched.title, "Updated");
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn tenant_scope_is_enforced_and_filters_rows_on_sqlite() {
        use rume_data::model::TenantScope;
        use rume_data::persistence::SqliteBackend;

        let backend = SqliteBackend::in_memory().await.expect("sqlite");
        backend
            .execute(
                "CREATE TABLE tenant_posts (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL, \
                 title TEXT NOT NULL)",
            )
            .await
            .expect("schema");
        for (id, tenant, title) in [(1_i64, "acme", "a"), (2, "globex", "b"), (3, "acme", "c")] {
            backend
                .execute_params(
                    "INSERT INTO tenant_posts (id, tenant_id, title) VALUES (?, ?, ?)",
                    &[
                        DbValue::Int(id),
                        DbValue::Text(tenant.into()),
                        DbValue::Text(title.into()),
                    ],
                )
                .await
                .expect("insert");
        }

        let err = TenantPost::query()
            .get(&backend)
            .await
            .expect_err("unscoped query must fail");
        assert!(err.to_string().contains("requires tenant scope"), "{err}");

        let scope = TenantScope::<TenantPost>::new("acme").expect("scope");
        let posts = TenantPost::query()
            .for_tenant(&scope)
            .expect("scoped")
            .order_by(TenantPost::id.asc())
            .get(&backend)
            .await
            .expect("rows");
        assert_eq!(
            posts.iter().map(|post| post.id).collect::<Vec<_>>(),
            vec![1, 3]
        );

        let filtered = TenantPost::query()
            .for_tenant(&scope)
            .expect("scoped")
            .filter(TenantPost::title.eq("a".to_string()))
            .get(&backend)
            .await
            .expect("filtered");
        assert_eq!(filtered.len(), 1);

        let count = TenantPost::query()
            .for_tenant(&scope)
            .expect("scoped")
            .count(&backend)
            .await
            .expect("count");
        assert_eq!(count, 2);

        let all = TenantPost::query()
            .unscoped()
            .order_by(TenantPost::id.asc())
            .get(&backend)
            .await
            .expect("all rows");
        assert_eq!(all.len(), 3);
    }

    #[cfg(feature = "sqlite")]
    async fn tenant_posts_backend() -> rume_data::persistence::SqliteBackend {
        use rume_data::persistence::SqliteBackend;

        let backend = SqliteBackend::in_memory().await.expect("sqlite");
        backend
            .execute(
                "CREATE TABLE tenant_posts (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL, \
                 title TEXT NOT NULL)",
            )
            .await
            .expect("schema");
        for (id, tenant, title) in [(1_i64, "acme", "a"), (2, "globex", "b")] {
            backend
                .execute_params(
                    "INSERT INTO tenant_posts (id, tenant_id, title) VALUES (?, ?, ?)",
                    &[
                        DbValue::Int(id),
                        DbValue::Text(tenant.into()),
                        DbValue::Text(title.into()),
                    ],
                )
                .await
                .expect("insert");
        }
        backend
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn tenant_scoped_updates_require_scope_and_match_the_tenant() {
        let backend = tenant_posts_backend().await;

        let err = ModelUpdate::<TenantPost>::new("id", 1_i64)
            .set("title", "no-scope")
            .build_update(SqlDialect::Sqlite)
            .expect_err("tenant-scoped update must require a scope");
        assert!(err.to_string().contains("requires tenant scope"), "{err}");

        let acme = TenantScope::<TenantPost>::new("acme").expect("scope");
        let globex = TenantScope::<TenantPost>::new("globex").expect("scope");

        let mismatched = ModelUpdate::<TenantPost>::new("id", 1_i64)
            .set("title", "hijacked")
            .for_tenant(&globex)
            .expect("scope accepted")
            .execute(&backend)
            .await
            .expect_err("mismatched tenant must update zero rows");
        assert!(
            mismatched.to_string().contains("updated row not found"),
            "{mismatched}"
        );

        let stored = backend
            .query_scalar("SELECT title FROM tenant_posts WHERE id = 1")
            .await
            .expect("query")
            .expect("row");
        assert_eq!(stored, "a", "mismatched tenant must not modify the row");

        let updated = ModelUpdate::<TenantPost>::new("id", 1_i64)
            .set("title", "scoped")
            .for_tenant(&acme)
            .expect("scope accepted")
            .execute(&backend)
            .await
            .expect("matching tenant updates");
        assert_eq!(updated.title, "scoped");

        let admin = ModelUpdate::<TenantPost>::new("id", 2_i64)
            .set("title", "admin")
            .unscoped()
            .execute(&backend)
            .await
            .expect("unscoped update");
        assert_eq!(admin.title, "admin");

        let reassign = ModelUpdate::<TenantPost>::new("id", 1_i64)
            .set("tenant_id", "globex")
            .for_tenant(&acme)
            .expect("scope accepted")
            .build_update(SqlDialect::Sqlite)
            .expect_err("tenant-scoped updates must not move rows across tenants");
        assert!(
            reassign.to_string().contains("cannot change tenant column"),
            "{reassign}"
        );

        // Reassigning the tenant is only possible through the explicit escape hatch.
        assert!(
            ModelUpdate::<TenantPost>::new("id", 1_i64)
                .set("tenant_id", "globex")
                .unscoped()
                .build_update(SqlDialect::Sqlite)
                .is_ok()
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn has_many_and_has_one_loads_fail_closed_and_scope_by_tenant() {
        let backend = tenant_posts_backend().await;
        let acme = TenantScope::<TenantPost>::new("acme").expect("scope");
        let globex = TenantScope::<TenantPost>::new("globex").expect("scope");

        let many = HasMany::<TenantPost>::new("id", DbValue::Int(1));
        let err = many
            .load(&backend)
            .await
            .expect_err("tenant-scoped children must fail closed");
        assert!(err.to_string().contains("requires tenant scope"), "{err}");
        let err = many
            .first(&backend)
            .await
            .expect_err("tenant-scoped children must fail closed");
        assert!(err.to_string().contains("requires tenant scope"), "{err}");

        let scoped = many
            .load_for_tenant(&backend, &acme)
            .await
            .expect("scoped load");
        assert_eq!(
            scoped.iter().map(|post| post.id).collect::<Vec<_>>(),
            vec![1]
        );
        assert!(
            many.load_for_tenant(&backend, &globex)
                .await
                .expect("scoped load")
                .is_empty(),
            "has-many must not cross tenant boundaries"
        );
        assert!(
            many.first_for_tenant(&backend, &globex)
                .await
                .expect("scoped first")
                .is_none()
        );

        let one = HasOne::<TenantPost>::new("id", DbValue::Int(1));
        let err = one
            .load(&backend)
            .await
            .expect_err("tenant-scoped child must fail closed");
        assert!(err.to_string().contains("requires tenant scope"), "{err}");
        assert_eq!(
            one.load_for_tenant(&backend, &acme)
                .await
                .expect("scoped load")
                .map(|post| post.id),
            Some(1)
        );
        assert!(
            one.load_for_tenant(&backend, &globex)
                .await
                .expect("scoped load")
                .is_none(),
            "has-one must not cross tenant boundaries"
        );

        // Non-tenant models keep the plain load path.
        assert!(
            HasMany::<Post>::empty()
                .load(&backend)
                .await
                .expect("unset loads nothing")
                .is_empty()
        );
        assert!(
            HasOne::<Post>::empty()
                .load(&backend)
                .await
                .expect("unset loads nothing")
                .is_none()
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn belongs_to_load_fails_closed_for_tenant_models_and_scopes_loads() {
        let backend = tenant_posts_backend().await;
        let handle = BelongsTo::<TenantPost>::from_value(DbValue::Int(1));

        let err = handle
            .load(&backend)
            .await
            .expect_err("tenant-scoped relationship must fail closed");
        assert!(err.to_string().contains("requires tenant scope"), "{err}");

        let acme = TenantScope::<TenantPost>::new("acme").expect("scope");
        let globex = TenantScope::<TenantPost>::new("globex").expect("scope");

        let loaded = handle
            .load_for_tenant(&backend, &acme)
            .await
            .expect("load")
            .expect("row");
        assert_eq!(loaded.id, 1);
        assert!(
            handle
                .load_for_tenant(&backend, &globex)
                .await
                .expect("load")
                .is_none(),
            "a relationship must not cross tenant boundaries"
        );

        // Non-tenant models keep the plain load path.
        let unset = BelongsTo::<Post>::unset();
        assert!(
            unset
                .load(&backend)
                .await
                .expect("unset loads nothing")
                .is_none()
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn create_requires_tenant_column_or_unscoped() {
        let backend = tenant_posts_backend().await;
        let acme = TenantScope::<TenantPost>::new("acme").expect("scope");

        let err = ModelCreate::<TenantPost>::new(["title"])
            .set("title", "missing")
            .build_insert(SqlDialect::Sqlite)
            .expect_err("missing tenant column must fail");
        assert!(err.to_string().contains("requires tenant column"), "{err}");

        let null_err = ModelCreate::<TenantPost>::new(["title"])
            .set("tenant_id", DbValue::Null)
            .set("title", "null")
            .build_insert(SqlDialect::Sqlite)
            .expect_err("NULL tenant column must fail");
        assert!(
            null_err.to_string().contains("requires tenant column"),
            "{null_err}"
        );

        let empty_err = ModelCreate::<TenantPost>::new(["title"])
            .set("tenant_id", "")
            .set("title", "empty")
            .build_insert(SqlDialect::Sqlite)
            .expect_err("empty tenant column must fail");
        assert!(
            empty_err.to_string().contains("invalid tenant ID"),
            "{empty_err}"
        );

        let non_text_err = ModelCreate::<TenantPost>::new(["title"])
            .set("tenant_id", 7_i64)
            .set("title", "non-text")
            .build_insert(SqlDialect::Sqlite)
            .expect_err("non-text tenant column must fail");
        assert!(
            non_text_err
                .to_string()
                .contains("must be a text tenant ID"),
            "{non_text_err}"
        );

        // `unscoped` is the explicit escape hatch.
        assert!(
            ModelCreate::<TenantPost>::new(["title"])
                .set("title", "admin")
                .unscoped()
                .build_insert(SqlDialect::Sqlite)
                .is_ok()
        );

        let created = ModelCreate::<TenantPost>::new(["id", "title"])
            .set("id", 3_i64)
            .set("title", "scoped")
            .for_tenant(&acme)
            .expect("tenant set")
            .execute(&backend)
            .await
            .expect("insert");
        assert_eq!(created.tenant_id, "acme");
    }
}

/// Simulates MySQL's per-connection `LAST_INSERT_ID()` session state.
///
/// The pooled backend connection deliberately reports a *different* id than
/// the transaction that performed the insert, which is what a concurrent
/// insert on another pool connection looks like from the caller's side.
#[derive(Debug, Clone, Default)]
struct UnpinnedMysqlBackend {
    state: std::sync::Arc<std::sync::Mutex<MockMysqlState>>,
}

#[derive(Debug, Default)]
struct MockMysqlState {
    rows: Vec<(i64, String)>,
    backend_insert_id: Option<String>,
    tx_insert_id: Option<String>,
    backend_scalar_calls: usize,
    tx_scalar_calls: usize,
    committed: bool,
}

impl MockMysqlState {
    fn insert(&mut self, title: &str) -> i64 {
        let id = self.rows.len() as i64 + 1;
        self.rows.push((id, title.to_string()));
        id
    }

    fn row(&self, id: i64) -> Option<DbRow> {
        let (id, title) = self.rows.iter().find(|(row_id, _)| *row_id == id)?;
        Some(DbRow::new(
            ["id", "title", "views", "published_at"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            vec![
                DbValue::Int(*id),
                DbValue::Text(title.clone()),
                DbValue::Int(0),
                DbValue::Null,
            ],
        ))
    }
}

fn title_param(params: &[DbValue]) -> String {
    params
        .iter()
        .find_map(|value| match value {
            DbValue::Text(text) => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone)]
struct MockMysqlTx {
    state: std::sync::Arc<std::sync::Mutex<MockMysqlState>>,
}

impl rume_data::persistence::backend::DatabaseTransaction for MockMysqlTx {
    fn dialect(&self) -> SqlDialect {
        SqlDialect::MySql
    }

    fn execute_params(
        &self,
        _statement: &str,
        params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<u64, PersistenceError>> {
        let title = title_param(params);
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            let mut state = state.lock().unwrap();
            let id = state.insert(&title);
            state.tx_insert_id = Some(id.to_string());
            Ok(1)
        })
    }

    fn query_scalar_params(
        &self,
        _query: &str,
        _params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Option<String>, PersistenceError>>
    {
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            let mut state = state.lock().unwrap();
            state.tx_scalar_calls += 1;
            Ok(state.tx_insert_id.clone())
        })
    }

    fn fetch_all(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_optional(
        &self,
        _statement: &str,
        params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Option<DbRow>, PersistenceError>>
    {
        let id = params.iter().find_map(|value| match value {
            DbValue::Text(text) => text.parse::<i64>().ok(),
            DbValue::Int(id) => Some(*id),
            _ => None,
        });
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            let state = state.lock().unwrap();
            Ok(id.and_then(|id| state.row(id)))
        })
    }

    fn commit(
        &self,
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<(), PersistenceError>> {
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            state.lock().unwrap().committed = true;
            Ok(())
        })
    }

    fn rollback(
        &self,
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async { Ok(()) })
    }
}

impl DatabaseBackend for UnpinnedMysqlBackend {
    type Transaction = MockMysqlTx;

    fn ping(&self) -> rume_data::persistence::backend::BoxFuture<'_, Result<(), PersistenceError>> {
        Box::pin(async { Ok(()) })
    }

    fn execute_params(
        &self,
        _statement: &str,
        params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<u64, PersistenceError>> {
        let title = title_param(params);
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            let mut state = state.lock().unwrap();
            state.insert(&title);
            // Another concurrent insert owns this connection's session id.
            state.backend_insert_id = Some("999".to_string());
            Ok(1)
        })
    }

    fn query_scalar_params(
        &self,
        _query: &str,
        _params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Option<String>, PersistenceError>>
    {
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            let mut state = state.lock().unwrap();
            state.backend_scalar_calls += 1;
            Ok(state.backend_insert_id.clone())
        })
    }

    fn fetch_all(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Vec<DbRow>, PersistenceError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_optional(
        &self,
        _statement: &str,
        _params: &[DbValue],
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Option<DbRow>, PersistenceError>>
    {
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move {
            let state = state.lock().unwrap();
            // The foreign row the old unpinned path would have hydrated.
            Ok(state.row(999))
        })
    }

    fn begin_transaction(
        &self,
    ) -> rume_data::persistence::backend::BoxFuture<'_, Result<Self::Transaction, PersistenceError>>
    {
        let state = std::sync::Arc::clone(&self.state);
        Box::pin(async move { Ok(MockMysqlTx { state }) })
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::MySql
    }
}

#[tokio::test]
async fn mysql_insert_reads_last_insert_id_from_the_inserting_connection() {
    let backend = UnpinnedMysqlBackend::default();
    let created = ModelCreate::<Post>::new(["title"])
        .set("title", "mine")
        .execute(&backend)
        .await
        .expect("insert");

    assert_eq!(created.id, 1, "must not hydrate the foreign row");
    assert_eq!(created.title, "mine");

    let state = backend.state.lock().unwrap();
    assert_eq!(
        state.backend_scalar_calls, 0,
        "LAST_INSERT_ID() must run on the pinned transaction, not a pooled connection"
    );
    assert_eq!(state.tx_scalar_calls, 1);
    assert!(state.committed);
}
