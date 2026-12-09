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
#[fills(Post, crate = rume_data::model)]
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
         WHERE \"posts\".\"views\" > $1 AND \"posts\".\"body\" IS NOT NULL \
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
    let create = Post::create().id(1).title("Hello".to_string()).admin(true);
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

    let missing = Post::create().title("only title".to_string()).missing();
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
        .title("new".to_string())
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

mod nested_fill {
    use rume_data::model::FillFrom;
    use rume_macros::Fill;

    pub mod models {
        use rume_macros::Model;

        #[derive(Debug, PartialEq, Model)]
        #[model(table = "nested_items", crate = "rume_data::model")]
        pub struct NestedItem {
            #[key]
            pub id: i64,
            pub name: String,
        }
    }

    // The model lives in a submodule: the `models::` prefix must be kept.
    #[derive(Fill)]
    #[fills(models::NestedItem, crate = rume_data::model)]
    pub struct NewNestedItem {
        pub name: String,
    }

    pub fn apply(
        create: models::NestedItemCreate,
        input: NewNestedItem,
    ) -> models::NestedItemCreate {
        // The generated trait impl is usable through FillFrom.
        FillFrom::fill_from(create, input)
    }
}

#[test]
fn fill_derive_preserves_path_prefix_and_implements_fill_from() {
    let create = nested_fill::apply(
        nested_fill::models::NestedItem::create().id(1),
        nested_fill::NewNestedItem {
            name: "Nested".into(),
        },
    );
    let insert = create.build_insert(SqlDialect::Sqlite).expect("insert");
    assert_eq!(
        insert.params,
        vec![DbValue::Int(1), DbValue::Text("Nested".into())]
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
        .title("x".to_string())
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

#[derive(Debug, PartialEq, Model)]
#[model(table = "tenant_blogs", crate = "rume_data::model")]
struct TenantBlog {
    #[key]
    id: i64,
    #[tenant]
    tenant_id: String,
    #[has_many(foreign_key = "blog_id")]
    comments: rume_data::model::HasMany<TenantComment>,
}

#[derive(Debug, PartialEq, Model)]
#[model(table = "tenant_comments", crate = "rume_data::model")]
struct TenantComment {
    #[key]
    id: i64,
    #[tenant]
    tenant_id: String,
    #[column("blog_id")]
    blog: i64,
}

#[test]
fn column_value_reads_regular_columns_only() {
    use rume_data::model::{HasMany, HasOne, Model};

    let blog = Blog {
        id: 7,
        title: "Blog".into(),
        entries: HasMany::empty(),
        featured: HasOne::empty(),
    };
    assert_eq!(blog.column_value("id"), Some(DbValue::Int(7)));
    assert_eq!(
        blog.column_value("title"),
        Some(DbValue::Text("Blog".into()))
    );
    assert_eq!(blog.column_value("blog_id"), None);
    assert_eq!(blog.column_value("missing"), None);
}

#[tokio::test]
async fn eager_loading_batches_relationships() {
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    for schema in [
        "CREATE TABLE blogs (id INTEGER PRIMARY KEY, title TEXT NOT NULL)",
        "CREATE TABLE entries (id INTEGER PRIMARY KEY, blog_id INTEGER NOT NULL, body TEXT NOT NULL)",
        "CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT NOT NULL, is_admin INTEGER NOT NULL, views INTEGER NOT NULL, body TEXT)",
        "CREATE TABLE comments (id INTEGER PRIMARY KEY, body TEXT NOT NULL, post_id INTEGER)",
    ] {
        backend.execute(schema).await.expect("schema");
    }
    for (id, title) in [(7_i64, "seven"), (8, "eight")] {
        backend
            .execute_params(
                "INSERT INTO blogs (id, title) VALUES (?, ?)",
                &[DbValue::Int(id), DbValue::Text(title.into())],
            )
            .await
            .expect("blog");
    }
    for (id, blog_id, body) in [(1_i64, 7_i64, "one"), (2, 7, "two"), (3, 8, "three")] {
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
            .expect("entry");
    }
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
        .expect("post");
    for (id, body, post_id) in [
        (1_i64, "a", DbValue::Int(7)),
        (2, "b", DbValue::Int(7)),
        (3, "c", DbValue::Null),
    ] {
        backend
            .execute_params(
                "INSERT INTO comments (id, body, post_id) VALUES (?, ?, ?)",
                &[DbValue::Int(id), DbValue::Text(body.into()), post_id],
            )
            .await
            .expect("comment");
    }

    let blogs = Blog::query()
        .with(Blog::eager_entries())
        .with(Blog::eager_featured())
        .order_by(Blog::id.asc())
        .get(&backend)
        .await
        .expect("blogs");
    assert_eq!(blogs.len(), 2);
    blogs[0].entries.with_loaded(|entries| {
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.parent == 7));
    });
    blogs[1]
        .entries
        .with_loaded(|entries| assert_eq!(entries.len(), 1));
    blogs[0]
        .featured
        .with_loaded(|featured| assert_eq!(featured.expect("featured").id, 1));
    blogs[1]
        .featured
        .with_loaded(|featured| assert_eq!(featured.expect("featured").id, 3));

    let comments = Comment::query()
        .with(Comment::eager_post())
        .order_by(Comment::id.asc())
        .get(&backend)
        .await
        .expect("comments");
    assert_eq!(comments.len(), 3);
    comments[0]
        .post
        .with_loaded(|post| assert_eq!(post.expect("post").id, 7));
    comments[1]
        .post
        .with_loaded(|post| assert_eq!(post.expect("post").id, 7));
    comments[2].post.with_loaded(|post| assert!(post.is_none()));

    let first = Blog::query()
        .with(Blog::eager_entries())
        .order_by(Blog::id.asc())
        .first(&backend)
        .await
        .expect("first")
        .expect("blog");
    first
        .entries
        .with_loaded(|entries| assert_eq!(entries.len(), 2));

    let none = Blog::query()
        .filter(Blog::id.eq(999_i64))
        .with(Blog::eager_entries())
        .get(&backend)
        .await
        .expect("empty");
    assert!(none.is_empty());
}

#[tokio::test]
async fn eager_loading_mirrors_the_parent_tenant_scope() {
    use rume_data::model::TenantScope;
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    backend
        .execute("CREATE TABLE tenant_blogs (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL)")
        .await
        .expect("blogs");
    backend
        .execute(
            "CREATE TABLE tenant_comments (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL, blog_id INTEGER NOT NULL)",
        )
        .await
        .expect("comments");
    backend
        .execute_params(
            "INSERT INTO tenant_blogs (id, tenant_id) VALUES (?, ?)",
            &[DbValue::Int(1), DbValue::Text("acme".into())],
        )
        .await
        .expect("blog");
    for (id, tenant, blog) in [(1_i64, "acme", 1_i64), (2, "other", 1)] {
        backend
            .execute_params(
                "INSERT INTO tenant_comments (id, tenant_id, blog_id) VALUES (?, ?, ?)",
                &[
                    DbValue::Int(id),
                    DbValue::Text(tenant.into()),
                    DbValue::Int(blog),
                ],
            )
            .await
            .expect("comment");
    }

    let scope = TenantScope::<TenantBlog>::new("acme").expect("scope");
    let blogs = TenantBlog::query()
        .for_tenant(&scope)
        .expect("tenant")
        .with(TenantBlog::eager_comments())
        .get(&backend)
        .await
        .expect("blogs");
    assert_eq!(blogs.len(), 1);
    blogs[0].comments.with_loaded(|comments| {
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].tenant_id, "acme");
    });
}

#[tokio::test]
async fn eager_loading_never_attaches_another_tenants_children() {
    use rume_data::persistence::{DatabaseBackend, SqliteBackend};

    let backend = SqliteBackend::in_memory().await.expect("sqlite");
    backend
        .execute("CREATE TABLE tenant_blogs (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL)")
        .await
        .expect("blogs");
    backend
        .execute(
            "CREATE TABLE tenant_comments (id INTEGER PRIMARY KEY, tenant_id TEXT NOT NULL, blog_id INTEGER NOT NULL)",
        )
        .await
        .expect("comments");
    for (id, tenant) in [(1_i64, "acme"), (2, "other")] {
        backend
            .execute_params(
                "INSERT INTO tenant_blogs (id, tenant_id) VALUES (?, ?)",
                &[DbValue::Int(id), DbValue::Text(tenant.into())],
            )
            .await
            .expect("blog");
    }
    // Comment 2 belongs to "other" but shares blog 1's foreign key.
    for (id, tenant, blog) in [(1_i64, "acme", 1_i64), (2, "other", 1)] {
        backend
            .execute_params(
                "INSERT INTO tenant_comments (id, tenant_id, blog_id) VALUES (?, ?, ?)",
                &[
                    DbValue::Int(id),
                    DbValue::Text(tenant.into()),
                    DbValue::Int(blog),
                ],
            )
            .await
            .expect("comment");
    }

    let blogs = TenantBlog::query()
        .unscoped()
        .order_by(TenantBlog::id.asc())
        .with(TenantBlog::eager_comments())
        .get(&backend)
        .await
        .expect("blogs");
    assert_eq!(blogs.len(), 2);
    blogs[0].comments.with_loaded(|comments| {
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].tenant_id, "acme");
    });
    blogs[1]
        .comments
        .with_loaded(|comments| assert!(comments.is_empty()));
}
