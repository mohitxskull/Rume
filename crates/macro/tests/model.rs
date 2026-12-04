use rume_data::model::{DbRow, DbValue, FromRow, SqlDialect};
use rume_macros::{Fill, Model};

#[derive(Debug, PartialEq, Model)]
#[model(table = "posts", crate = "rume_data::model")]
struct Post {
    #[key]
    id: i64,
    title: String,
    #[column("is_admin")]
    admin: bool,
    #[default]
    views: i64,
    body: Option<String>,
}

#[derive(Fill)]
#[fills(Post)]
struct NewPost {
    title: String,
    #[fill(column = "is_admin")]
    admin: bool,
    #[fill(skip)]
    #[allow(dead_code)]
    tags: Vec<String>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "tenant_posts", crate = "rume_data::model")]
struct TenantPost {
    #[key]
    id: i64,
    #[tenant]
    tenant_id: String,
    title: String,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "factory_posts", crate = "rume_data::model")]
struct FactoryPost {
    #[key]
    #[default]
    id: i64,
    name: String,
    #[default]
    active: bool,
    note: Option<String>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "comments", crate = "rume_data::model")]
struct Comment {
    #[key]
    id: i64,
    body: String,
    #[belongs_to(column = "post_id")]
    post: rume_data::model::BelongsTo<Post>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "blogs", crate = "rume_data::model")]
struct Blog {
    #[key]
    id: i64,
    title: String,
    #[has_many]
    entries: rume_data::model::HasMany<Entry>,
    #[has_one(foreign_key = "blog_id")]
    featured: rume_data::model::HasOne<Entry>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "entries", crate = "rume_data::model")]
struct Entry {
    #[key]
    id: i64,
    #[column("blog_id")]
    parent: i64,
    body: String,
}

#[test]
fn model_derive_generates_metadata_columns_and_typed_query() {
    assert_eq!(Post::TABLE, "posts");
    assert_eq!(Post::PRIMARY_KEY, "id");
    assert_eq!(Post::COLUMNS, &["id", "title", "is_admin", "views", "body"]);

    let query = Post::query()
        .filter(Post::views.gt(10) & Post::body.is_not_null())
        .order_by(Post::id.desc())
        .limit(5)
        .build(SqlDialect::Postgres)
        .expect("build query");
    assert_eq!(
        query.sql,
        "SELECT \"id\", \"title\", \"is_admin\", \"views\", \"body\" FROM \"posts\" \
         WHERE (\"posts\".\"views\" > $1 AND \"posts\".\"body\" IS NOT NULL) \
         ORDER BY \"posts\".\"id\" DESC LIMIT $2"
    );
    assert_eq!(query.params, vec![DbValue::Int(10), DbValue::Int(5)]);
}

#[test]
fn model_derive_hydrates_rows_and_defaults_missing_columns() {
    let row = DbRow::new(
        vec![
            "id".into(),
            "title".into(),
            "is_admin".into(),
            "body".into(),
        ],
        vec![
            DbValue::Int(7),
            DbValue::Text("Hello".into()),
            DbValue::Bool(true),
            DbValue::Null,
        ],
    );

    let post = <Post as FromRow>::from_row(&row).expect("hydrate Post");
    assert_eq!(
        post,
        Post {
            id: 7,
            title: "Hello".into(),
            admin: true,
            views: 0,
            body: None,
        }
    );
}

#[test]
fn model_derive_generates_typed_insert_and_update_builders() {
    let create = Post::create().id(1).title("Hello").admin(true);
    assert!(create.missing().is_empty());
    let insert = create.build_insert(SqlDialect::Postgres).expect("insert");
    assert_eq!(
        insert.sql,
        "INSERT INTO \"posts\" (\"id\", \"is_admin\", \"title\") VALUES ($1, $2, $3)"
    );
    assert_eq!(
        insert.params,
        vec![
            DbValue::Int(1),
            DbValue::Bool(true),
            DbValue::Text("Hello".into())
        ]
    );

    let missing = Post::create().title("only title").missing();
    assert_eq!(missing, ["id", "is_admin"]);

    let post = Post {
        id: 7,
        title: "old".into(),
        admin: false,
        views: 3,
        body: None,
    };
    let update = post
        .update()
        .title("new")
        .build_update(SqlDialect::Sqlite)
        .expect("update");
    assert_eq!(
        update.sql,
        "UPDATE \"posts\" SET \"title\" = ? WHERE \"id\" = ?"
    );
    assert_eq!(
        update.params,
        vec![DbValue::Text("new".into()), DbValue::Int(7)]
    );
}

#[test]
fn fill_derive_sets_matching_and_renamed_columns() {
    let create = Post::create().id(1).fill(NewPost {
        title: "Filled".into(),
        admin: true,
        tags: vec!["ignored".into()],
    });

    let insert = create.build_insert(SqlDialect::Sqlite).expect("insert");
    assert_eq!(
        insert.sql,
        "INSERT INTO \"posts\" (\"id\", \"is_admin\", \"title\") VALUES (?, ?, ?)"
    );
    assert_eq!(
        insert.params,
        vec![
            DbValue::Int(1),
            DbValue::Bool(true),
            DbValue::Text("Filled".into())
        ]
    );
}

#[test]
fn tenant_models_require_and_apply_scope() {
    use rume_data::model::TenantScope;

    assert_eq!(
        <TenantPost as rume_data::model::Model>::TENANT_COLUMN,
        Some("tenant_id")
    );
    let scope = TenantScope::<TenantPost>::new("acme").expect("scope");

    let err = TenantPost::query()
        .build(SqlDialect::Sqlite)
        .expect_err("unscoped query must fail");
    assert!(err.to_string().contains("requires tenant scope"), "{err}");

    let query = TenantPost::query()
        .for_tenant(&scope)
        .expect("scoped")
        .build(SqlDialect::Sqlite)
        .expect("SQL");
    assert!(
        query.sql.contains("\"tenant_posts\".\"tenant_id\" = ?"),
        "{}",
        query.sql
    );
    assert_eq!(query.params, vec![DbValue::Text("acme".into())]);

    let insert = TenantPost::create()
        .id(1)
        .title("x")
        .for_tenant(&scope)
        .build_insert(SqlDialect::Sqlite)
        .expect("insert");
    assert!(insert.sql.contains("\"tenant_id\""), "{}", insert.sql);

    assert!(TenantScope::<TenantPost>::new("bad tenant").is_err());
}

#[tokio::test]
async fn factories_build_defaults_and_create_rows() {
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    let built = FactoryPost::factory().with_name("built".into()).build();
    assert_eq!(
        built,
        FactoryPost {
            id: 0,
            name: "built".into(),
            active: false,
            note: None,
        }
    );

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    backend
        .execute(
            "CREATE TABLE factory_posts (id INTEGER PRIMARY KEY AUTOINCREMENT, \
             name TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 0, note TEXT)",
        )
        .await
        .expect("schema");

    let created = FactoryPost::factory()
        .with_name("created".into())
        .create(&backend)
        .await
        .expect("create");
    assert_eq!(created.id, 1);
    assert_eq!(created.name, "created");
    assert!(!created.active);
    assert_eq!(created.note, None);
}

#[test]
fn belongs_to_hydrates_the_foreign_key_column() {
    let row = DbRow::new(
        vec!["id".into(), "body".into(), "post_id".into()],
        vec![DbValue::Int(1), DbValue::Text("hi".into()), DbValue::Int(7)],
    );

    let comment = <Comment as FromRow>::from_row(&row).expect("hydrate comment");
    assert_eq!(
        comment,
        Comment {
            id: 1,
            body: "hi".into(),
            post: rume_data::model::BelongsTo::from_value(DbValue::Int(7)),
        }
    );
    assert_eq!(Comment::COLUMNS, &["id", "body", "post_id"]);
}

#[tokio::test]
async fn belongs_to_loads_the_related_row() {
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    backend
        .execute(
            "CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT NOT NULL, \
             is_admin INTEGER NOT NULL, views INTEGER NOT NULL, body TEXT)",
        )
        .await
        .expect("schema");
    backend
        .execute_params(
            "INSERT INTO posts (id, title, is_admin, views, body) VALUES (?, ?, ?, ?, ?)",
            &[
                DbValue::Int(7),
                DbValue::Text("Hello".into()),
                DbValue::Bool(false),
                DbValue::Int(3),
                DbValue::Null,
            ],
        )
        .await
        .expect("seed");

    let comment = Comment {
        id: 1,
        body: "hi".into(),
        post: rume_data::model::BelongsTo::from_value(DbValue::Int(7)),
    };
    let loaded = comment
        .post
        .load(&backend)
        .await
        .expect("load")
        .expect("post exists");
    assert_eq!(loaded.id, 7);
    assert_eq!(loaded.title, "Hello");

    let unset = Comment {
        id: 2,
        body: "x".into(),
        post: rume_data::model::BelongsTo::unset(),
    };
    assert!(unset.post.load(&backend).await.expect("unset").is_none());
}

#[test]
fn has_relationships_hydrate_from_the_parent_key() {
    let row = DbRow::new(
        vec!["id".into(), "title".into()],
        vec![DbValue::Int(7), DbValue::Text("Blog".into())],
    );

    let blog = <Blog as FromRow>::from_row(&row).expect("hydrate blog");
    assert_eq!(blog.entries.foreign_key(), "blog_id");
    assert_eq!(blog.entries.parent_key(), &DbValue::Int(7));
    assert_eq!(blog.featured.foreign_key(), "blog_id");
    assert_eq!(blog.featured.parent_key(), &DbValue::Int(7));
    assert_eq!(Blog::COLUMNS, &["id", "title"]);
}

#[tokio::test]
async fn has_relationships_load_child_rows() {
    use rume_data::model::{HasMany, HasOne};
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    backend
        .execute("CREATE TABLE entries (id INTEGER PRIMARY KEY, blog_id INTEGER NOT NULL, body TEXT NOT NULL)")
        .await
        .expect("schema");
    for (id, blog_id, body) in [(1_i64, 7_i64, "one"), (2, 7, "two"), (3, 8, "other")] {
        backend
            .execute_params(
                "INSERT INTO entries (id, blog_id, body) VALUES (?, ?, ?)",
                &[
                    DbValue::Int(id),
                    DbValue::Int(blog_id),
                    DbValue::Text(body.into()),
                ],
            )
            .await
            .expect("insert");
    }

    let blog = Blog {
        id: 7,
        title: "Blog".into(),
        entries: HasMany::new("blog_id", DbValue::Int(7)),
        featured: HasOne::new("blog_id", DbValue::Int(7)),
    };

    let entries = blog.entries.load(&backend).await.expect("entries");
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.parent == 7));

    let featured = blog
        .featured
        .load(&backend)
        .await
        .expect("featured")
        .expect("one entry");
    assert_eq!(featured.parent, 7);

    let empty = Blog {
        id: 9,
        title: "Empty".into(),
        entries: HasMany::empty(),
        featured: HasOne::empty(),
    };
    assert!(empty.entries.load(&backend).await.expect("none").is_empty());
    assert!(empty.featured.load(&backend).await.expect("none").is_none());
}
