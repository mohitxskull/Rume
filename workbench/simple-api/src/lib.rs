//! Scenario 1: A small API with routing, validation, configuration, and persistence.
//!
//! Proves that Rume stays simple and lightweight for standard REST APIs without
//! requiring modular monolith ceremony or enterprise infrastructure.

use std::path::Path;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use garde::Validate;
use rume::app::Rume;
use rume::app::builder::RumeBuilder;
use rume::error::AppError;
use rume::model::Model;
use rume::module::Module;
use rume::persistence::migration::Migrator;
use rume::persistence::pool::DatabasePool;
use rume::persistence::sqlite::SqliteBackend;
use rume::routing::Router as RumeRouter;
use rume::validation::ValidatedJson;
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

/// Loads typed application configuration through Rume's configuration system.
pub fn load_config(root_dir: &Path) -> Result<AppConfig, rume::config::ConfigError> {
    rume::config::load_in(root_dir)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Model)]
#[model(table = "items", crate = "rume::model")]
pub struct Item {
    #[key]
    pub id: String,
    pub title: String,
    pub description: Option<String>,
    pub price_cents: u64,
    pub created_at: i64,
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
    rume::embed_migrations!("migrations").with_rume_core(rume::persistence::SqlDialect::Sqlite)
}

/// Mounts the items REST API as one module owning its database pool.
struct ItemsModule {
    pool: DatabasePool<SqliteBackend>,
}

impl Module for ItemsModule {
    fn name(&self) -> &str {
        "items"
    }

    fn register_routes(&self, router: RumeRouter) -> RumeRouter {
        let items = RumeRouter::new()
            .get("/items", list_items)
            .post("/items", create_item)
            .get("/items/{id}", get_item)
            .delete("/items/{id}", delete_item)
            .with_state(self.pool.clone());
        router.merge_stateless(items)
    }
}

/// Builds the application: a stateless health probe plus the items module.
pub fn build_app(pool: DatabasePool<SqliteBackend>) -> RumeBuilder<(), (), ()> {
    Rume::new()
        .get("/health", || async { "ok" })
        .register_module(ItemsModule { pool })
}

async fn create_item(
    State(pool): State<DatabasePool<SqliteBackend>>,
    ValidatedJson(payload): ValidatedJson<CreateItemRequest>,
) -> Result<(StatusCode, Json<Item>), AppError> {
    let item = Item {
        id: format!("item_{}", uuid::Uuid::new_v4().simple()),
        title: payload.title,
        description: payload.description,
        price_cents: payload.price_cents,
        created_at: rume::now().timestamp_millis(),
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
    .map_err(|_| AppError::internal("failed to create item"))?;

    Ok((StatusCode::CREATED, Json(item)))
}

async fn get_item(
    State(pool): State<DatabasePool<SqliteBackend>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Item>, AppError> {
    Item::find(pool.backend(), id)
        .await
        .map_err(|_| AppError::internal("failed to load item"))?
        .map(Json)
        .ok_or_else(|| AppError::not_found("item not found"))
}

async fn list_items(
    State(pool): State<DatabasePool<SqliteBackend>>,
) -> Result<Json<Vec<Item>>, AppError> {
    let items = Item::query()
        .order_by(Item::created_at.asc())
        .get(pool.backend())
        .await
        .map_err(|_| AppError::internal("failed to list items"))?;

    Ok(Json(items))
}

async fn delete_item(
    State(pool): State<DatabasePool<SqliteBackend>>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, AppError> {
    let rows = pool
        .execute_params("DELETE FROM items WHERE id = $1", &rume::params![&id])
        .await
        .map_err(|_| AppError::internal("failed to delete item"))?;

    if rows > 0 {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(AppError::not_found("item not found"))
    }
}
