//! Scenario 1: A small API with routing, validation, configuration, and persistence.
//!
//! Proves that Rume stays simple and lightweight for standard REST APIs without
//! requiring modular monolith ceremony or enterprise infrastructure.

use std::path::Path;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use garde::Validate;
use rume::graphql::{GraphQlConfig, graphql_routes_from_builder};
use rume::model::Model;
use rume::openapi::{OpenApiInfo, OpenApiSpec, generate_openapi};
use rume::persistence::migration::Migrator;
use rume::persistence::pool::DatabasePool;
use rume::persistence::sqlite::SqliteBackend;
use rume::realtime::{
    RealtimeConfig, RealtimeEvent, RealtimeHub, RealtimeTicketSigner, sse_handler, ws_handler,
};
use rume::routing::{RouteInfo, RouteRegistry};
use rume::ui::{Alert, Button, ButtonKind, Field, InputKind, Table, Tone};
use rume::views::{View, ViewContext, html};
use rume::workflow::{Advance, Engine, Run, SqlWorkflowStore, Workflow};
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

/// Generated gRPC types for the items service.
pub mod items_v1 {
    tonic::include_proto!("items.v1");
}

/// gRPC implementation backed by the same item model as the REST routes.
struct ItemsGrpc {
    pool: DatabasePool<SqliteBackend>,
}

#[tonic::async_trait]
impl items_v1::items_server::Items for ItemsGrpc {
    async fn list(
        &self,
        _request: tonic::Request<items_v1::ListRequest>,
    ) -> Result<tonic::Response<items_v1::ListResponse>, tonic::Status> {
        let items = Item::query()
            .order_by(Item::created_at.asc())
            .get(self.pool.backend())
            .await
            .map_err(|_| tonic::Status::internal("failed to list items"))?;
        Ok(tonic::Response::new(items_v1::ListResponse {
            titles: items.into_iter().map(|item| item.title).collect(),
        }))
    }
}

/// Shared application state: the database pool, workflow engine, and realtime hub.
#[derive(Clone)]
pub struct AppState {
    pub pool: DatabasePool<SqliteBackend>,
    pub workflows: Arc<Engine<SqlWorkflowStore<SqliteBackend>>>,
    pub hub: RealtimeHub,
}

/// Workbench-only ticket signer with a fixed development secret.
pub fn realtime_signer() -> RealtimeTicketSigner {
    RealtimeTicketSigner::new(b"workbench-simple-api-realtime-dev-secret")
        .expect("development secret is at least 32 bytes")
}

/// Builds the router and ensures the workflow journal schema is present.
pub async fn build_app(
    pool: DatabasePool<SqliteBackend>,
) -> Result<Router, rume::workflow::StoreError> {
    let workflow_store = SqlWorkflowStore::from_migrated(pool.backend_arc()).await?;
    let hub = RealtimeHub::new(RealtimeConfig::default());
    let state = AppState {
        pool,
        workflows: Arc::new(Engine::new(workflow_store)),
        hub: hub.clone(),
    };
    let graphql = graphql_routes_from_builder(
        async_graphql::Schema::build(
            QueryRoot,
            async_graphql::EmptyMutation,
            async_graphql::EmptySubscription,
        )
        .data(state.pool.clone()),
        GraphQlConfig::default(),
    );
    let grpc_routes =
        tonic::service::Routes::new(items_v1::items_server::ItemsServer::new(ItemsGrpc {
            pool: state.pool.clone(),
        }));
    let app = Router::new()
        .route("/", get(index_page))
        .route("/health", get(|| async { "ok" }))
        .route("/items", post(create_item).get(list_items))
        .route("/items/{id}", get(get_item).delete(delete_item))
        .route("/workflows/quote", post(quote))
        .route("/openapi.json", get(openapi_json))
        .route("/ws/{room}", get(ws_handler))
        .route("/sse/{room}", get(sse_handler))
        .with_state(state)
        .merge(graphql)
        .layer(Extension(hub))
        .layer(Extension(realtime_signer()));
    Ok(rume::grpc::mount_grpc_routes(app, grpc_routes))
}

/// GraphQL projection of an item.
#[derive(async_graphql::SimpleObject)]
struct ItemNode {
    id: String,
    title: String,
    price_cents: u64,
}

/// GraphQL query root backed by the same pool as the REST routes.
struct QueryRoot;

#[async_graphql::Object]
impl QueryRoot {
    async fn items(
        &self,
        ctx: &async_graphql::Context<'_>,
    ) -> async_graphql::Result<Vec<ItemNode>> {
        let pool = ctx.data::<DatabasePool<SqliteBackend>>()?;
        let items = Item::query()
            .order_by(Item::created_at.asc())
            .get(pool.backend())
            .await
            .map_err(|_| async_graphql::Error::new("failed to list items"))?;
        Ok(items
            .into_iter()
            .map(|item| ItemNode {
                id: item.id,
                title: item.title,
                price_cents: item.price_cents,
            })
            .collect())
    }
}

/// Returns the OpenAPI 3.1 document for the API surface.
async fn openapi_json() -> Json<OpenApiSpec> {
    let mut registry = RouteRegistry::new();
    for (method, path, name) in [
        (axum::http::Method::GET, "/items", "items.index"),
        (axum::http::Method::POST, "/items", "items.create"),
        (axum::http::Method::GET, "/items/{id}", "items.show"),
        (axum::http::Method::DELETE, "/items/{id}", "items.destroy"),
        (
            axum::http::Method::POST,
            "/workflows/quote",
            "workflows.quote",
        ),
    ] {
        registry.register(RouteInfo {
            method,
            path: path.into(),
            name: Some(name.into()),
            params: if path.contains('{') {
                vec!["id".into()]
            } else {
                Vec::new()
            },
            matchers: vec![],
            request_schema: None,
        });
    }
    Json(generate_openapi(
        &registry,
        OpenApiInfo::new("Simple API", "0.1.0").with_description("Workbench API surface"),
    ))
}

/// Renders the HTML index with the typed view layer and UI primitives.
async fn index_page(
    State(state): State<AppState>,
) -> Result<axum::response::Html<String>, rume::error::AppError> {
    let items: Vec<Item> = state
        .pool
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
        <form method="post" action="/items">
            { Field::new("title", "Title")
                .input(|input| input.kind(InputKind::Text))
                .hint("At least 3 characters.")
                .render() }
            { Button::new("Create item").kind(ButtonKind::Submit).render() }
        </form>
    };
    let page = View::page("Simple API")
        .body(body)
        .render(&ViewContext::new());
    Ok(axum::response::Html(page.into_string()))
}

/// Request for a price quote.
#[derive(Debug, Serialize, Deserialize)]
pub struct QuoteRequest {
    pub price_cents: u64,
}

/// Completed quote produced by [`QuoteWorkflow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteOutput {
    pub subtotal: u64,
    pub tax: u64,
    pub total: u64,
}

/// Durable quote workflow: each computation is a recorded step.
#[derive(Debug, Serialize, Deserialize)]
pub struct QuoteWorkflow {
    pub price_cents: u64,
}

impl Workflow for QuoteWorkflow {
    const NAME: &'static str = "items.quote";
    type Output = QuoteOutput;

    async fn run(self, run: &Run) -> Result<Self::Output, rume::workflow::Error> {
        let subtotal = run
            .step("subtotal", async {
                Ok::<_, rume::workflow::Error>(self.price_cents)
            })
            .await?;
        let tax = run
            .step("tax", async {
                Ok::<_, rume::workflow::Error>(subtotal * 8 / 100)
            })
            .await?;
        Ok(QuoteOutput {
            subtotal,
            tax,
            total: subtotal + tax,
        })
    }
}

/// Starts and advances the quote workflow, which is journaled in SQL.
async fn quote(
    State(state): State<AppState>,
    Json(request): Json<QuoteRequest>,
) -> Result<Json<QuoteOutput>, rume::error::AppError> {
    let advance = state
        .workflows
        .start_and_advance(QuoteWorkflow {
            price_cents: request.price_cents,
        })
        .await
        .map_err(|_| rume::error::AppError::internal("workflow advance failed"))?;
    match advance {
        Advance::Completed(output) => Ok(Json(output)),
        _ => Err(rume::error::AppError::internal("workflow did not complete")),
    }
}

async fn create_item(
    State(state): State<AppState>,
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

    state
        .pool
        .execute_params(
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

    state
        .hub
        .publish(
            "default",
            "items",
            RealtimeEvent {
                event: "item.created".into(),
                data: serde_json::json!({ "id": item.id, "title": item.title }),
                id: None,
                socket_id: None,
            },
        )
        .await
        .map_err(|_| rume::error::AppError::internal("failed to publish item event"))?;

    Ok((StatusCode::CREATED, Json(item)))
}

async fn get_item(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Item>, StatusCode> {
    Item::find(state.pool.backend(), id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn list_items(
    State(state): State<AppState>,
) -> Result<Json<Vec<Item>>, rume::error::AppError> {
    let items = Item::query()
        .order_by(Item::created_at.asc())
        .get(state.pool.backend())
        .await
        .map_err(|_| rume::error::AppError::internal("failed to list items"))?;

    Ok(Json(items))
}

async fn delete_item(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, StatusCode> {
    let rows = state
        .pool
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
