//! Runnable entry point for the modular monolith workbench.

use std::sync::Arc;

use rume::events::EventBus;
use tokio::sync::RwLock;
use workbench_modular_monolith::build_modular_monolith;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let boot_log = Arc::new(RwLock::new(Vec::new()));
    build_modular_monolith(Arc::new(EventBus::new()), Arc::clone(&boot_log))
        .run()
        .await?;
    Ok(())
}
