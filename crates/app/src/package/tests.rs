use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::routing::Router;
use rume_data::persistence::migration::{Migration, Migrator};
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
    migration_ids: &'static [&'static str],
    rume_version_req: Option<&'static str>,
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
            migration_ids: &[],
            rume_version_req: None,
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

    fn rume_version_req(&self) -> Option<&'static str> {
        self.rume_version_req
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
        // Why one migrator per id: `Migrator::add_migration` panics on a
        // duplicate id by contract, so a duplicate can only reach the
        // registrar from separate calls. Registering each id separately lets
        // the test exercise the registrar's own duplicate check.
        for id in self.migration_ids {
            let migrator = Migrator::new().add_migration(Migration::from_sql(
                *id,
                "test migration",
                "SELECT 1",
            ));
            registrar.migration(migrator)?;
        }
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

#[tokio::test]
async fn duplicate_package_name_fails_closed() {
    let first = TestPackage::new("billing");
    let second = TestPackage {
        module_name: "billing-two",
        health_name: "billing-two",
        ..TestPackage::new("billing")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(first)
            .package(second)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::DuplicatePackage { package }) if package == "billing"
    ));
}

#[tokio::test]
async fn packages_are_recorded_in_the_manifest() {
    let zeta = TestPackage {
        rume_version_req: Some("^0.1.0"),
        ..TestPackage::new("zeta")
    };
    let alpha = TestPackage::new("alpha");

    let manifest = Rume::builder(test_ctx(BTreeMap::new()))
        .package(zeta)
        .package(alpha)
        .build_manifest()
        .expect("manifest builds");

    assert_eq!(
        manifest
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
    assert_eq!(manifest.packages[0].version, "1.2.3");
    assert_eq!(
        manifest.packages[1].rume_version_req.as_deref(),
        Some("^0.1.0")
    );
}

#[tokio::test]
async fn packages_register_modules_in_installation_order() {
    let parts = Rume::builder(test_ctx(BTreeMap::new()))
        .package(TestPackage::new("first"))
        .package(TestPackage::new("second"))
        .into_test_parts()
        .expect("package app builds");

    let names: Vec<&str> = parts.modules.iter().map(|module| module.name()).collect();
    assert_eq!(names, ["first", "second"]);
}

#[tokio::test]
async fn package_migrations_preserve_installation_order() {
    let first = TestPackage {
        migration_ids: &["20260101_001_first", "20260101_002_first"],
        ..TestPackage::new("first")
    };
    let second = TestPackage {
        migration_ids: &["20260102_001_second"],
        ..TestPackage::new("second")
    };

    let builder = Rume::builder(test_ctx(BTreeMap::new()))
        .package(first)
        .package(second);

    let ids: Vec<String> = builder
        .package_migrations()
        .migrations()
        .iter()
        .map(|migration| migration.id.clone())
        .collect();
    assert_eq!(
        ids,
        [
            "20260101_001_first",
            "20260101_002_first",
            "20260102_001_second"
        ]
    );

    builder.into_test_parts().expect("package app builds");
}

#[tokio::test]
async fn duplicate_migration_across_packages_fails_closed() {
    let first = TestPackage {
        migration_ids: &["20260101_001_shared"],
        ..TestPackage::new("first")
    };
    let second = TestPackage {
        migration_ids: &["20260101_001_shared"],
        ..TestPackage::new("second")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(first)
            .package(second)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::DuplicateMigration { package, id })
            if package == "second" && id == "20260101_001_shared"
    ));
}

#[tokio::test]
async fn duplicate_migration_within_package_fails_closed() {
    let package = TestPackage {
        migration_ids: &["20260101_001_dup", "20260101_001_dup"],
        ..TestPackage::new("billing")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(package)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::DuplicateMigration { package, id })
            if package == "billing" && id == "20260101_001_dup"
    ));
}

fn leaked_requirement(requirement: String) -> &'static str {
    Box::leak(requirement.into_boxed_str())
}

#[tokio::test]
async fn package_version_requirement_matches_current_rume() {
    let exact = TestPackage {
        rume_version_req: Some(RUME_VERSION),
        ..TestPackage::new("exact")
    };
    Rume::builder(test_ctx(BTreeMap::new()))
        .package(exact)
        .into_test_parts()
        .expect("exact version requirement matches");

    let caret = TestPackage {
        rume_version_req: Some(leaked_requirement(format!("^{RUME_VERSION}"))),
        ..TestPackage::new("caret")
    };
    Rume::builder(test_ctx(BTreeMap::new()))
        .package(caret)
        .into_test_parts()
        .expect("caret version requirement matches");

    let major_minor = RUME_VERSION
        .rsplit_once('.')
        .map_or(RUME_VERSION, |(v, _)| v);
    let exact = TestPackage {
        rume_version_req: Some(leaked_requirement(major_minor.to_string())),
        ..TestPackage::new("major-minor")
    };
    Rume::builder(test_ctx(BTreeMap::new()))
        .package(exact)
        .into_test_parts()
        .expect("exact major/minor requirement matches");
}

#[tokio::test]
async fn package_version_mismatch_fails_closed() {
    let package = TestPackage {
        rume_version_req: Some("^999.0.0"),
        ..TestPackage::new("outdated")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(package)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::IncompatibleRumeVersion {
            package,
            actual,
            ..
        }) if package == "outdated" && actual == RUME_VERSION
    ));
}

#[tokio::test]
async fn invalid_version_requirement_fails_closed() {
    let package = TestPackage {
        rume_version_req: Some("~0.1"),
        ..TestPackage::new("invalid")
    };

    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(package)
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::InvalidRumeVersionRequirement { package, .. })
            if package == "invalid"
    ));
}

#[cfg(feature = "static-embed")]
#[derive(rust_embed::RustEmbed)]
#[folder = "src/package/test_assets"]
struct TestAssets;

#[cfg(feature = "static-embed")]
struct AssetPackage {
    name: &'static str,
    namespace: &'static str,
}

#[cfg(feature = "static-embed")]
impl RumePackage for AssetPackage {
    fn name(&self) -> &'static str {
        self.name
    }

    fn version(&self) -> &'static str {
        "1.0.0"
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
        registrar.assets::<TestAssets>(self.namespace)?;
        Ok(())
    }
}

#[cfg(feature = "static-embed")]
#[tokio::test]
async fn package_asset_namespace_is_validated() {
    for namespace in ["", "..", "a/b", "a\u{0}b"] {
        let err = build_err(
            Rume::builder(test_ctx(BTreeMap::new()))
                .package(AssetPackage {
                    name: "assets",
                    namespace,
                })
                .into_test_parts(),
        );
        assert!(
            matches!(
                err,
                BuildError::Package(PackageError::InvalidAssetNamespace { .. })
            ),
            "namespace {namespace:?} should be rejected, got {err:?}"
        );
    }
}

#[cfg(feature = "static-embed")]
#[tokio::test]
async fn duplicate_asset_namespace_across_packages_fails_closed() {
    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(AssetPackage {
                name: "first",
                namespace: "billing",
            })
            .package(AssetPackage {
                name: "second",
                namespace: "billing",
            })
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::DuplicateAssetNamespace {
            package,
            namespace,
            existing_package,
        }) if package == "second"
            && namespace == "billing"
            && existing_package == "first"
    ));
}

#[cfg(feature = "static-embed")]
#[tokio::test]
async fn package_assets_colliding_with_application_route_fail_closed() {
    let err = build_err(
        Rume::builder(test_ctx(BTreeMap::new()))
            .package(AssetPackage {
                name: "assets",
                namespace: "billing",
            })
            .get("/vendor/billing/app.js", || async { "app" })
            .into_test_parts(),
    );

    assert!(matches!(
        err,
        BuildError::Package(PackageError::AssetRouteCollision { package, namespace, path })
            if package == "assets"
                && namespace == "billing"
                && path == "/vendor/billing/app.js"
    ));
}

#[cfg(feature = "static-embed")]
#[tokio::test]
async fn package_assets_serve_under_vendor_namespace_with_etag() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt as _;

    let parts = Rume::builder(test_ctx(BTreeMap::new()))
        .package(AssetPackage {
            name: "assets",
            namespace: "billing",
        })
        .into_test_parts()
        .expect("asset package builds");

    let router = parts.router;
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/vendor/billing/hello.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    let etag = response
        .headers()
        .get(header::ETAG)
        .expect("embedded assets set an ETag")
        .to_str()
        .unwrap()
        .to_string();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"hello from package assets\n");

    let not_modified = router
        .oneshot(
            Request::builder()
                .uri("/vendor/billing/hello.txt")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
}
