//! Runnable entry point for the modular monolith workbench.

use std::sync::Arc;

use rume::events::EventBus;
use tokio::sync::RwLock;
use workbench_modular_monolith::{build_modular_monolith, connect_and_migrate};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let database_url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite::memory:".to_string());
    let pool = connect_and_migrate(&database_url).await?;

    let boot_log = Arc::new(RwLock::new(Vec::new()));
    build_modular_monolith(pool, Arc::new(EventBus::new()), boot_log)
        .run()
        .await?;
    Ok(())
}
