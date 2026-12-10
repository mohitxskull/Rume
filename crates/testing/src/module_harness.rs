//! Isolated module integration testing harness.
//!
//! Allows testing an individual application module in complete isolation,
//! executing its lifecycle hooks (`on_start`/`on_shutdown`) and verifying its
//! routes and state without booting the full application.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rume_app::app::{Availability, Lifecycle, ProjectPaths};
use rume_app::module::Module;
use rume_app::module::context::ModuleContext;
use rume_app::module::error::ModuleError;
use rume_http::routing::Router;

use crate::app::TestApp;

/// An isolated test harness for verifying a single application module.
pub struct ModuleHarness<M: Module> {
    module: Arc<M>,
    ctx: ModuleContext,
    is_started: Arc<AtomicBool>,
    dependencies: Vec<Arc<dyn Module>>,
}

impl<M: Module> ModuleHarness<M> {
    /// Creates a new test harness for the specified module.
    pub fn for_module(module: M) -> Self {
        let name = module.name();
        let paths = ProjectPaths::from_current_dir();
        let availability = Availability::new();
        let lifecycle = Lifecycle::new();
        let ctx = ModuleContext::new(name, paths, availability, lifecycle);

        Self {
            module: Arc::new(module),
            ctx,
            is_started: Arc::new(AtomicBool::new(false)),
            dependencies: Vec::new(),
        }
    }

    /// Replaces the project paths exposed to the module context.
    pub fn with_paths(mut self, paths: ProjectPaths) -> Self {
        self.ctx.paths = paths;
        self
    }

    /// Registers a dependency module started before this module and stopped after it.
    pub fn with_dependency(mut self, module: impl Module + 'static) -> Self {
        self.dependencies.push(Arc::new(module));
        self
    }

    /// Accesses the module's scoped context.
    pub fn context(&self) -> &ModuleContext {
        &self.ctx
    }

    /// Accesses the underlying module instance.
    pub fn module(&self) -> &M {
        &self.module
    }

    /// Executes dependency modules' and then this module's `on_start` lifecycle hook.
    pub async fn start(&self) -> Result<(), ModuleError> {
        for dependency in &self.dependencies {
            let dep_ctx = ModuleContext::new(
                dependency.name(),
                self.ctx.paths.clone(),
                self.ctx.availability.clone(),
                self.ctx.lifecycle.clone(),
            );
            if let Err(err) = dependency.on_start(&dep_ctx).await {
                return Err(ModuleError::StartupFailed {
                    module: dependency.name().to_string(),
                    message: err.to_string(),
                });
            }
        }
        let res = self.module.on_start(&self.ctx).await;
        if let Err(err) = res {
            return Err(ModuleError::StartupFailed {
                module: self.module.name().to_string(),
                message: err.to_string(),
            });
        }
        self.is_started.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Executes this module's and then dependency modules' `on_shutdown` hooks in reverse order.
    pub async fn shutdown(&self) {
        if self.is_started.swap(false, Ordering::SeqCst) {
            self.module.on_shutdown(&self.ctx).await;
            for dependency in self.dependencies.iter().rev() {
                let dep_ctx = ModuleContext::new(
                    dependency.name(),
                    self.ctx.paths.clone(),
                    self.ctx.availability.clone(),
                    self.ctx.lifecycle.clone(),
                );
                dependency.on_shutdown(&dep_ctx).await;
            }
        }
    }

    /// Builds a lightweight [`TestApp`] containing the routes owned by this module and its dependencies.
    pub fn test_app(&self) -> TestApp {
        let mut router = Router::new();
        for dependency in &self.dependencies {
            router = dependency.register_routes(router);
        }
        let router = self.module.register_routes(router);
        TestApp::new(router)
    }

    /// Collects all health checks registered by this module.
    pub fn health_checks(&self) -> rume_http::routing::HealthChecks {
        let mut checks = rume_http::routing::HealthChecks::new();
        self.module.register_health_checks(&mut checks);
        checks
    }

    /// Runs all health checks registered by this module and returns their report.
    pub async fn run_health_checks(&self) -> rume_http::routing::HealthReport {
        let checks = self.health_checks();
        checks.run().await
    }
}

impl<M: Module> Drop for ModuleHarness<M> {
    fn drop(&mut self) {
        if !self.is_started.swap(false, Ordering::SeqCst) {
            return;
        }
        tracing::warn!(
            "ModuleHarness for '{}' dropped while started; running on_shutdown",
            self.module.name()
        );
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| {
                    handle.block_on(async {
                        self.module.on_shutdown(&self.ctx).await;
                        for dependency in self.dependencies.iter().rev() {
                            let dep_ctx = ModuleContext::new(
                                dependency.name(),
                                self.ctx.paths.clone(),
                                self.ctx.availability.clone(),
                                self.ctx.lifecycle.clone(),
                            );
                            dependency.on_shutdown(&dep_ctx).await;
                        }
                    });
                });
            }
            _ => tracing::warn!(
                "ModuleHarness for '{}' could not run on_shutdown synchronously; call shutdown().await before dropping",
                self.module.name()
            ),
        }
    }
}
