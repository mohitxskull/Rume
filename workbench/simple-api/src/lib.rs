//! Scenario 1: A small API with routing, validation, configuration, and persistence.
//!
//! Proves that Rume stays simple and lightweight for standard REST APIs without
//! requiring modular monolith ceremony or enterprise infrastructure.

use std::path::Path;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use garde::Validate;
use rume::persistence::PersistenceError;
use rume::persistence::migration::Migrator;
use rume::persistence::pool::DatabasePool;
use rume::persistence::row::{DbRow, FromRow};
use rume::persistence::sqlite::SqliteBackend;
use rume::ui::{Alert, Button, ButtonKind, Field, InputKind, Table, Tone};
use rume::views::{View, ViewContext, html};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub app_name: String,
    pub port: u16,
    #[serde(default = "default_database_url")]
    pub database_url: String,
}

fn default_database_url() -> String {
    "sqlite::memory:".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            app_name: "simple-api".into(),
            port: 8080,
            database_url: default_database_url(),
        }
    }
}

/// Loads typed application configuration through Rume's configuration system.
pub fn load_config(root_dir: &Path) -> Result<AppConfig, rume::config::ConfigError> {
    rume::config::load_in(root_dir)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub price_cents: u64,
    pub created_at: i64,
}

impl FromRow for Item {
    fn from_row(row: &DbRow) -> Result<Self, PersistenceError> {
        let price_int: i64 = row.get("price_cents")?;
        Ok(Self {
            id: row.get("id")?,
            title: row.get("title")?,
            description: row.get_opt("description")?,
            price_cents: price_int.max(0) as u64,
            created_at: row.get("created_at")?,
        })
    }
}

#[derive(Debug, Serialize, Deserialize, Validate)]
pub struct CreateItemRequest {
    #[garde(length(min = 3, max = 100))]
    pub title: String,
    #[garde(skip)]
    pub description: Option<String>,
    #[garde(range(min = 1, max = 1_000_000))]
    pub price_cents: u64,
}

pub fn migrator() -> Migrator {
    rume::embed_migrations!("migrations").with_rume_core("sqlite")
}

pub fn build_app(pool: DatabasePool<SqliteBackend>) -> Router {
    Router::new()
        .route("/", get(index_page))
        .route("/health", get(|| async { "ok" }))
        .route("/items", post(create_item).get(list_items))
        .route("/items/{id}", get(get_item).delete(delete_item))
        .with_state(pool)
}

/// Renders the HTML index with the typed view layer and UI primitives.
async fn index_page(
    State(pool): State<DatabasePool<SqliteBackend>>,
) -> Result<axum::response::Html<String>, rume::error::AppError> {
    let items: Vec<Item> = pool
        .fetch_all_as(
            "SELECT id, title, description, price_cents, created_at FROM items ORDER BY created_at ASC",
            &[],
        )
        .await
        .map_err(|_| rume::error::AppError::internal("failed to list items"))?;

    let mut table = Table::new(["Title", "Price", "Description"]).caption("Items");
    for item in &items {
        table = table.row([
            item.title.clone(),
            format!("{:.2}", item.price_cents as f64 / 100.0),
            item.description.clone().unwrap_or_default(),
        ]);
    }

    let body = html! {
        <h1>"Simple API"</h1>
        { Alert::new("Rendered with rume-views and rume-ui.").tone(Tone::Info).render() }
        { table.empty("No items yet.").render() }
        { Field::new("title", "Title")
            .input(|input| input.kind(InputKind::Text))
            .hint("At least 3 characters.")
            .render() }
        { Button::new("Create item").kind(ButtonKind::Submit).render() }
    };
    let page = View::page("Simple API")
        .body(body)
        .render(&ViewContext::new());
    Ok(axum::response::Html(page.into_string()))
}

async fn create_item(
    State(pool): State<DatabasePool<SqliteBackend>>,
    Json(payload): Json<CreateItemRequest>,
) -> Result<(StatusCode, Json<Item>), rume::error::AppError> {
    if let Err(e) = payload.validate() {
        return Err(rume::error::AppError::Validation {
            details: vec![rume::error::ValidationErrorDetail {
                field: "request".to_string(),
                message: e.to_string(),
            }],
        });
    }

    let item = Item {
        id: format!("item_{}", uuid::Uuid::new_v4().simple()),
        title: payload.title,
        description: payload.description,
        price_cents: payload.price_cents,
        created_at: chrono_now_millis(),
    };

    pool.execute_params(
        "INSERT INTO items (id, title, description, price_cents, created_at) VALUES ($1, $2, $3, $4, $5)",
        &rume::params![
            &item.id,
            &item.title,
            &item.description,
            item.price_cents as i64,
            item.created_at,
        ],
    )
    .await
    .map_err(|_| rume::error::AppError::internal("failed to create item"))?;

    Ok((StatusCode::CREATED, Json(item)))
}

async fn get_item(
    State(pool): State<DatabasePool<SqliteBackend>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Item>, StatusCode> {
    let item: Option<Item> = pool
        .fetch_optional_as(
            "SELECT id, title, description, price_cents, created_at FROM items WHERE id = $1",
            &rume::params![&id],
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    item.map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn list_items(
    State(pool): State<DatabasePool<SqliteBackend>>,
) -> Result<Json<Vec<Item>>, rume::error::AppError> {
    let items: Vec<Item> = pool
        .fetch_all_as(
            "SELECT id, title, description, price_cents, created_at FROM items ORDER BY created_at ASC",
            &[],
        )
        .await
        .map_err(|_| rume::error::AppError::internal("failed to list items"))?;

    Ok(Json(items))
}

async fn delete_item(
    State(pool): State<DatabasePool<SqliteBackend>>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, StatusCode> {
    let rows = pool
        .execute_params("DELETE FROM items WHERE id = $1", &rume::params![&id])
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if rows > 0 {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

fn chrono_now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
