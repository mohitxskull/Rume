//! Scenario 2: A modular monolith with independent business domains.
//!
//! Demonstrates:
//! - Clear domain boundaries (`catalog` and `orders` modules).
//! - Explicit module dependency declaration (`orders` depends on `catalog`).
//! - Decoupled inter-module communication via asynchronous events (`OrderPlacedEvent`).
//! - Topological startup order and reverse-order shutdown hooks.
//! - SQLite persistence with embedded migrations shared by both domains.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use rume::FromRow;
use rume::app::Rume;
use rume::app::builder::RumeBuilder;
use rume::error::AppError;
use rume::events::{Event, EventBus};
use rume::module::{BoxFuture, Module, ModuleContext, ModuleHookResult};
use rume::persistence::config::DatabaseConfig;
use rume::persistence::migration::Migrator;
use rume::persistence::pool::DatabasePool;
use rume::persistence::sqlite::SqliteBackend;
use rume::routing::Router;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

// ------------------------------------------------------------------------------------------------
// Persistence
// ------------------------------------------------------------------------------------------------

/// Embedded schema migrations for the catalog and orders domains.
pub fn migrator() -> Migrator {
    rume::embed_migrations!("migrations").with_rume_core(rume::persistence::SqlDialect::Sqlite)
}

/// Opens the workbench database and applies pending migrations.
///
/// In-memory SQLite databases are per-connection, so the pool is capped at one
/// connection for them; file-backed databases use the normal pool size.
pub async fn connect_and_migrate(
    database_url: &str,
) -> Result<DatabasePool<SqliteBackend>, rume::persistence::PersistenceError> {
    let max_connections = if database_url.contains(":memory:") {
        1
    } else {
        5
    };
    let config = DatabaseConfig::new(database_url).with_max_connections(max_connections);
    let backend = SqliteBackend::new(&config).await?;
    let pool = DatabasePool::new(backend, config);
    migrator().run_pending(pool.backend()).await?;
    Ok(pool)
}

// ------------------------------------------------------------------------------------------------
// Inter-Module Domain Events
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderPlacedEvent {
    pub order_id: String,
    pub product_id: String,
    pub quantity: u32,
}

impl Event for OrderPlacedEvent {
    const TYPE: &'static str = "orders.order_placed";
}

// ------------------------------------------------------------------------------------------------
// Domain 1: Catalog Module
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, FromRow)]
pub struct Product {
    pub id: String,
    pub name: String,
    pub stock: u32,
    pub price_cents: u64,
}

#[derive(Clone)]
pub struct CatalogState {
    pub pool: DatabasePool<SqliteBackend>,
    pub boot_log: Arc<RwLock<Vec<String>>>,
}

pub struct CatalogModule {
    state: CatalogState,
    event_bus: Arc<EventBus>,
}

impl CatalogModule {
    pub fn new(
        pool: DatabasePool<SqliteBackend>,
        event_bus: Arc<EventBus>,
        boot_log: Arc<RwLock<Vec<String>>>,
    ) -> Self {
        Self {
            state: CatalogState { pool, boot_log },
            event_bus,
        }
    }
}

impl Module for CatalogModule {
    fn name(&self) -> &str {
        "catalog"
    }

    fn dependencies(&self) -> Vec<&str> {
        Vec::new()
    }

    fn on_start<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ModuleHookResult> {
        let boot_log = Arc::clone(&self.state.boot_log);
        let pool = self.state.pool.clone();
        let event_bus = Arc::clone(&self.event_bus);

        Box::pin(async move {
            boot_log.write().await.push("catalog:started".to_string());

            // Decoupled listener: reserve inventory when an order is placed.
            event_bus.subscribe_fn::<OrderPlacedEvent, _, _>(move |event: &OrderPlacedEvent| {
                let pool = pool.clone();
                let pid = event.product_id.clone();
                let qty = event.quantity;
                async move {
                    // Conditional update keeps the check and the decrement atomic.
                    let updated = pool
                        .execute_params(
                            "UPDATE products SET stock = stock - $1 WHERE id = $2 AND stock >= $3",
                            &rume::params![qty as i64, &pid, qty as i64],
                        )
                        .await
                        .map_err(|err| rume::events::EventError::ListenerError {
                            event_type: OrderPlacedEvent::TYPE,
                            message: format!("failed to reserve stock for product {pid}: {err}"),
                        })?;

                    if updated == 0 {
                        let product = pool
                            .fetch_optional_as::<Product>(
                                "SELECT id, name, stock, price_cents FROM products WHERE id = $1",
                                &rume::params![&pid],
                            )
                            .await
                            .map_err(|err| rume::events::EventError::ListenerError {
                                event_type: OrderPlacedEvent::TYPE,
                                message: format!("failed to load product {pid}: {err}"),
                            })?;
                        let message = match product {
                            None => format!("unknown product {pid}"),
                            Some(product) => format!(
                                "insufficient stock for product {pid}: requested {qty}, available {}",
                                product.stock
                            ),
                        };
                        return Err(rume::events::EventError::ListenerError {
                            event_type: OrderPlacedEvent::TYPE,
                            message,
                        });
                    }
                    Ok(())
                }
            });

            Ok(())
        })
    }

    fn on_shutdown<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ()> {
        let boot_log = Arc::clone(&self.state.boot_log);
        Box::pin(async move {
            boot_log.write().await.push("catalog:stopped".to_string());
        })
    }

    fn register_routes(&self, router: Router) -> Router {
        let catalog_router = Router::new()
            .get("/catalog/products", list_products)
            .get("/catalog/products/{id}", get_product)
            .with_state(self.state.clone());

        router.merge(catalog_router)
    }
}

async fn list_products(State(state): State<CatalogState>) -> Result<Json<Vec<Product>>, AppError> {
    state
        .pool
        .fetch_all_as::<Product>(
            "SELECT id, name, stock, price_cents FROM products ORDER BY id",
            &[],
        )
        .await
        .map(Json)
        .map_err(|_| AppError::internal("failed to list products"))
}

async fn get_product(
    State(state): State<CatalogState>,
    Path(id): Path<String>,
) -> Result<Json<Product>, AppError> {
    state
        .pool
        .fetch_optional_as::<Product>(
            "SELECT id, name, stock, price_cents FROM products WHERE id = $1",
            &rume::params![&id],
        )
        .await
        .map_err(|_| AppError::internal("failed to load product"))?
        .map(Json)
        .ok_or_else(|| AppError::not_found(format!("product {id} not found")))
}

// ------------------------------------------------------------------------------------------------
// Domain 2: Orders Module
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, FromRow)]
pub struct Order {
    pub id: String,
    pub product_id: String,
    pub quantity: u32,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateOrderPayload {
    pub product_id: String,
    pub quantity: u32,
}

#[derive(Clone)]
pub struct OrdersState {
    pub pool: DatabasePool<SqliteBackend>,
    pub event_bus: Arc<EventBus>,
    pub boot_log: Arc<RwLock<Vec<String>>>,
}

pub struct OrdersModule {
    state: OrdersState,
}

impl OrdersModule {
    pub fn new(
        pool: DatabasePool<SqliteBackend>,
        event_bus: Arc<EventBus>,
        boot_log: Arc<RwLock<Vec<String>>>,
    ) -> Self {
        Self {
            state: OrdersState {
                pool,
                event_bus,
                boot_log,
            },
        }
    }
}

impl Module for OrdersModule {
    fn name(&self) -> &str {
        "orders"
    }

    fn dependencies(&self) -> Vec<&str> {
        vec!["catalog"]
    }

    fn on_start<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ModuleHookResult> {
        let boot_log = Arc::clone(&self.state.boot_log);
        Box::pin(async move {
            boot_log.write().await.push("orders:started".to_string());
            Ok(())
        })
    }

    fn on_shutdown<'a>(&'a self, _ctx: &'a ModuleContext) -> BoxFuture<'a, ()> {
        let boot_log = Arc::clone(&self.state.boot_log);
        Box::pin(async move {
            boot_log.write().await.push("orders:stopped".to_string());
        })
    }

    fn register_routes(&self, router: Router) -> Router {
        let orders_router = Router::new()
            .post("/orders", create_order)
            .get("/orders", list_orders)
            .with_state(self.state.clone());

        router.merge(orders_router)
    }
}

async fn create_order(
    State(state): State<OrdersState>,
    Json(payload): Json<CreateOrderPayload>,
) -> Result<(StatusCode, Json<Order>), AppError> {
    if payload.quantity == 0 {
        return Err(AppError::bad_request("quantity must be greater than zero"));
    }

    let order = Order {
        id: format!("ord_{}", uuid::Uuid::new_v4().simple()),
        product_id: payload.product_id.clone(),
        quantity: payload.quantity,
        status: "confirmed".into(),
    };

    state
        .pool
        .execute_params(
            "INSERT INTO orders (id, product_id, quantity, status) VALUES ($1, $2, $3, $4)",
            &rume::params![
                &order.id,
                &order.product_id,
                order.quantity as i64,
                &order.status,
            ],
        )
        .await
        .map_err(|_| AppError::internal("failed to create order"))?;

    // Publish inter-module decoupled domain event synchronously; roll back order on failure.
    if state
        .event_bus
        .publish_sync(&OrderPlacedEvent {
            order_id: order.id.clone(),
            product_id: payload.product_id,
            quantity: payload.quantity,
        })
        .await
        .is_err()
    {
        let _ = state
            .pool
            .execute_params(
                "DELETE FROM orders WHERE id = $1",
                &rume::params![&order.id],
            )
            .await;
        return Err(AppError::conflict("order could not be placed"));
    }

    Ok((StatusCode::CREATED, Json(order)))
}

async fn list_orders(State(state): State<OrdersState>) -> Result<Json<Vec<Order>>, AppError> {
    state
        .pool
        .fetch_all_as::<Order>(
            "SELECT id, product_id, quantity, status FROM orders ORDER BY id",
            &[],
        )
        .await
        .map(Json)
        .map_err(|_| AppError::internal("failed to list orders"))
}

// ------------------------------------------------------------------------------------------------
// Modular Monolith Application Assembly
// ------------------------------------------------------------------------------------------------

pub fn build_modular_monolith(
    pool: DatabasePool<SqliteBackend>,
    event_bus: Arc<EventBus>,
    boot_log: Arc<RwLock<Vec<String>>>,
) -> RumeBuilder<(), (), ()> {
    Rume::new()
        .register_module(CatalogModule::new(
            pool.clone(),
            Arc::clone(&event_bus),
            Arc::clone(&boot_log),
        ))
        .register_module(OrdersModule::new(pool, event_bus, boot_log))
}
