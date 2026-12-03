use rume_data::model::{DbRow, DbValue, FromRow, SqlDialect};
use rume_macros::Model;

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
