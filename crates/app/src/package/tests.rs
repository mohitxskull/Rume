use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::routing::Router;
use rume_http::routing::{HealthCheck, HealthCheckResult};

use super::*;
use crate::app::context::AppContext;
use crate::app::paths::ProjectPaths;
use crate::app::state::Availability;
use crate::app::{BuildError, Rume};
use crate::module::Module;
use rume_http::routing::HealthChecks;

#[derive(Debug)]
struct TestModule {
    name: &'static str,
}

impl Module for TestModule {
    fn name(&self) -> &str {
        self.name
    }
}

#[derive(Debug)]
struct TestHealth {
    name: String,
}

impl HealthCheck for TestHealth {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = HealthCheckResult> + Send>> {
        let name = self.name.clone();
        Box::pin(async move { HealthCheckResult::ok(name, "healthy") })
    }
}

struct TestPackage {
    name: &'static str,
    module_name: &'static str,
    health_name: &'static str,
    default_key: &'static str,
    default_value: &'static str,
    booted: Arc<AtomicBool>,
    fail_boot: bool,
}

impl TestPackage {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            module_name: name,
            health_name: name,
            default_key: "billing.rate_limit",
            default_value: "10",
            booted: Arc::new(AtomicBool::new(false)),
            fail_boot: false,
        }
    }
}

impl RumePackage for TestPackage {
    fn name(&self) -> &'static str {
        self.name
    }

    fn version(&self) -> &'static str {
        "1.2.3"
    }

    fn register<E, C, S>(
        &self,
        registrar: &mut PackageRegistrar<'_, E, C, S>,
    ) -> Result<(), PackageError>
    where
        E: Clone + Send + Sync + 'static,
        C: Clone + Send + Sync + 'static,
        S: Clone + Send + Sync + 'static,
    {
        registrar.module(TestModule {
            name: self.module_name,
        });
        registrar.middleware(
            MiddlewareSlot::Global,
            self.name,
            |router: Router<AppContext<E, C, S>>| router,
        );
        registrar.command("billing:sync", "sync billing", |_ctx| async {
            Ok::<(), std::io::Error>(())
        });
        registrar.config_default::<BTreeMap<String, String>, _>(|config| {
            config
                .entry(self.default_key.to_string())
                .or_insert_with(|| self.default_value.to_string());
        });
        registrar.health_check(TestHealth {
            name: self.health_name.to_string(),
        })?;
        Ok(())
    }

    fn boot(&self, ctx: &PackageContext) -> Result<(), PackageError> {
        assert_eq!(ctx.package, self.name);
        assert_eq!(ctx.version, "1.2.3");
        if self.fail_boot {
            return Err(PackageError::Boot {
                package: self.name.to_string(),
                message: "boom".to_string(),
            });
        }
        self.booted.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn test_ctx(config: BTreeMap<String, String>) -> AppContext<(), BTreeMap<String, String>, ()> {
    AppContext::new(
        (),
        config,
        ProjectPaths::from_current_dir(),
        Availability::new(),
        HealthChecks::new(),
        (),
    )
}

fn build_err<T>(result: Result<T, BuildError>) -> BuildError {
    match result {
        Ok(_) => panic!("expected application build to fail"),
        Err(err) => err,
    }
}

#[tokio::test]
async fn package_registers_module_middleware_task_health_and_boot() {
    let package = TestPackage::new("billing");
    let booted = Arc::clone(&package.booted);
    let mut config = BTreeMap::new();
    config.insert("billing.rate_limit".to_string(), "3".to_string());

    let parts = Rume::builder(test_ctx(config))
        .package(package)
        .into_test_parts()
        .expect("package app builds");

    // Application configuration overrides the package default.
    assert_eq!(
        parts
            .ctx
            .config
            .get("billing.rate_limit")
            .map(String::as_str),
        Some("3")
    );
    assert!(parts.modules.iter().any(|m| m.name() == "billing"));
    assert!(booted.load(Ordering::SeqCst));

    let report = parts.ctx.health_checks.clone().run().await;
    assert_eq!(report.checks.len(), 1);
    assert!(report.is_healthy);
}

#[tokio::test]
async fn package_default_fills_missing_config_key() {
    let package = TestPackage::new("billing");

    let parts = Rume::builder(test_ctx(BTreeMap::new()))
        .package(package)
        .into_test_parts()
        .expect("package app builds");

    assert_eq!(
        parts
            .ctx
            .config
            .get("billing.rate_limit")
            .map(String::as_str),
        Some("10")
    );
}

#[tokio::test]
async fn packages_apply_defaults_in_installation_order() {
    let first = TestPackage {
        default_value: "10",
        ..TestPackage::new("first")
    };
    let second = TestPackage {
        default_value: "20",
        ..TestPackage::new("second")
    };

    let parts = Rume::builder(test_ctx(BTreeMap::new()))
        .package(first)
        .package(second)
        .into_test_parts()
        .expect("package app builds");

    assert_eq!(
        parts
            .ctx
            .config
            .get("billing.rate_limit")
            .map(String::as_str),
        Some("10"),
        "the first installed package owns the default"
    );
}

#[tokio::test]
async fn duplicate_module_across_packages_fails_closed() {
    let first = TestPackage::new("billing");
    let second = TestPackage {
        name: "billing-two",
        module_name: "billing",
        health_name: "billing-two",
        ..TestPackage::new("billing-two")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(first)
            .package(second)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Module(crate::module::ModuleError::DuplicateModule { name })
            if name == "billing"
    ));
}

#[tokio::test]
async fn duplicate_health_check_across_packages_fails_closed() {
    let first = TestPackage::new("billing");
    let second = TestPackage {
        name: "billing-two",
        module_name: "billing-two",
        health_name: "billing",
        ..TestPackage::new("billing-two")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(first)
            .package(second)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::DuplicateHealthCheck { name, .. })
            if name == "billing"
    ));
}

#[tokio::test]
async fn config_default_type_mismatch_fails_closed() {
    let ctx: AppContext<(), (), ()> = AppContext::new(
        (),
        (),
        ProjectPaths::from_current_dir(),
        Availability::new(),
        HealthChecks::new(),
        (),
    );

    let err = build_err(
        Rume::builder(ctx)
            .package(TestPackage::new("billing"))
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::ConfigDefault { .. })
    ));
}

#[tokio::test]
async fn boot_failure_aborts_build() {
    let package = TestPackage {
        fail_boot: true,
        ..TestPackage::new("billing")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(package)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::Boot { package, .. }) if package == "billing"
    ));
}
