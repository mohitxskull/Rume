//! Live PostgreSQL/MySQL conformance for the typed model layer.
//!
//! Exercises hydration, filters, aggregates, writes, and eager loading against
//! real servers so dialect differences (placeholders, `RETURNING`, types) are
//! caught outside SQLite.

#![cfg(feature = "model")]

use rume::model::{DatabaseBackend, DbValue, Model};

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
