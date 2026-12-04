//! {{name}}: a Rume package.

use std::future::Future;
use std::pin::Pin;

use rume::app::package::{PackageError, PackageRegistrar, RumePackage};
use rume::routing::{HealthCheck, HealthCheckResult};

/// The `{{name}}` package.
#[derive(Debug, Default)]
pub struct {{struct_name}};

impl {{struct_name}} {
    /// Creates the package.
    pub fn new() -> Self {
        Self
    }
}

impl RumePackage for {{struct_name}} {
    fn name(&self) -> &'static str {
        "{{name}}"
    }

    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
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
        registrar.health_check({{struct_name}}Health)?;
        Ok(())
    }
}

/// Entry point used by `rume package test` to boot an ephemeral app.
pub fn package() -> impl RumePackage {
    {{struct_name}}::new()
}

/// Sample health check contributed by the package.
#[derive(Debug)]
struct {{struct_name}}Health;

impl HealthCheck for {{struct_name}}Health {
    fn name(&self) -> &str {
        "{{name}}"
    }

    fn run(&self) -> Pin<Box<dyn Future<Output = HealthCheckResult> + Send>> {
        Box::pin(async { HealthCheckResult::ok("{{name}}", "ready") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_identity_is_stable() {
        let package = {{struct_name}}::new();
        assert_eq!(package.name(), "{{name}}");
        assert_eq!(package.version(), env!("CARGO_PKG_VERSION"));
    }
}
