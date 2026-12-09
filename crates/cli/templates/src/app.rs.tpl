use crate::config::Config;
use crate::env::Env;
use crate::routes;
use rume::app::{AppContext, Rume, init_tracing, shutdown_global_observability_async};
use rume::routing::health_routes;

#[derive(Clone)]
pub struct AppState;

pub fn build_router(
    ctx: AppContext<Env, Config, AppState>,
) -> rume::routing::Router<AppContext<Env, Config, AppState>> {
    let router = routes::router(ctx.clone());
    health_routes::<AppContext<Env, Config, AppState>>().merge(router)
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let env = rume::env::load::<Env>()?;
    let config = rume::config::load::<Config>()?;

    println!("starting {}...", config.app.name);

    // Application context: handlers access env/config/state via `State<AppContext<Env, Config, AppState>>`.
    let ctx = AppContext::builder(env.clone(), config)
        .state(AppState)
        .build();

    let router = build_router(ctx.clone());

    let mut builder = Rume::builder(ctx).router(router).bind((env.host, env.port));
    // `rume dev` exports RUME_DEV_TOKEN; without it the dev surface stays inert
    // and is never mounted in production.
    if let Some(dev) = rume::app::DevConfig::from_env() {
        builder = builder.dev(dev);
    }

    let run_result = builder.run().await;

    shutdown_global_observability_async().await;
    run_result?;

    Ok(())
}
