//! SQLite conformance for `ModelPath` route binding.

use std::sync::Arc;

use axum::Json;
use axum::extract::FromRef;
use axum::routing::get;
use rume::model::{DbValue, Model, ModelPath};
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

    let post: Post = app.get_res("/posts/1").await.assert_ok().json();
    assert_eq!(
        post,
        Post {
            id: 1,
            title: "Hello".into()
        }
    );

    app.get_res("/posts/2").await.assert_not_found();
    app.get_res("/posts/not-a-number")
        .await
        .assert_bad_request();
}
