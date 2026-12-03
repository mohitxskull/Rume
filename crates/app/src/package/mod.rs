//! Explicit, versioned application packages.
//!
//! A package is a value passed to [`RumeBuilder::package`](crate::app::builder::RumeBuilder::package).
//! It registers contributions through a [`PackageRegistrar`] in installation
//! order; there is no auto-discovery and no global package registry.
//!
//! Package configuration defaults are applied when the application router is
//! built, *before* the application's own values are consulted for insertion:
//! defaults only fill missing entries, so application configuration always
//! wins. Two packages that default the same key resolve in installation order.

use std::any::{Any, type_name};
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use axum::routing::Router;
use rume_http::routing::HealthCheck;

use crate::app::builder::{IntoHookResult, RumeBuilder};
use crate::app::context::AppContext;
use crate::app::paths::ProjectPaths;
use crate::app::state::{Availability, Lifecycle};
use crate::module::Module;
use crate::service::ServiceRegistry;

/// Errors raised while registering, configuring, or booting a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageError {
    /// A package registered a health check name that is already taken.
    DuplicateHealthCheck {
        /// Package that attempted the registration.
        package: String,
        /// Conflicting health check name.
        name: String,
    },
    /// A package config default targets a type the application config does not have.
    ConfigDefault {
        /// Package that contributed the default.
        package: String,
        /// Rust type the default expected.
        expected_type: &'static str,
        /// Explanation of the failure.
        message: String,
    },
    /// A package `boot` hook failed; startup is aborted.
    Boot {
        /// Package that failed.
        package: String,
        /// Diagnostic message.
        message: String,
    },
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateHealthCheck { package, name } => {
                write!(
                    f,
                    "package '{package}' registered duplicate health check '{name}'"
                )
            }
            Self::ConfigDefault {
                package,
                expected_type,
                message,
            } => write!(
                f,
                "package '{package}' config default for '{expected_type}' failed: {message}"
            ),
            Self::Boot { package, message } => {
                write!(f, "package '{package}' failed to boot: {message}")
            }
        }
    }
}

impl std::error::Error for PackageError {}

/// Runtime context passed to [`RumePackage::boot`].
#[derive(Clone, Debug)]
pub struct PackageContext {
    /// Package name.
    pub package: String,
    /// Package version.
    pub version: &'static str,
    /// Project directory layout.
    pub paths: ProjectPaths,
    /// Application availability state.
    pub availability: Availability,
    /// Application lifecycle state.
    pub lifecycle: Lifecycle,
    /// Explicit service bindings available to the package.
    pub services: ServiceRegistry,
}

/// A versioned extension installed explicitly with `RumeBuilder::package`.
///
/// `register` runs in installation order while the builder is composed; `boot`
/// runs once after all packages have registered and before the application
/// serves traffic. A boot error aborts startup.
pub trait RumePackage: Send + Sync + 'static {
    /// Unique package name (used in diagnostics and config provenance).
    fn name(&self) -> &'static str;

    /// Package version.
    fn version(&self) -> &'static str;

    /// Registers modules, middleware, commands, config defaults, and health checks.
    ///
    /// # Errors
    /// Any error aborts application construction.
    fn register<E, C, S>(
        &self,
        registrar: &mut PackageRegistrar<'_, E, C, S>,
    ) -> Result<(), PackageError>
    where
        E: Clone + Send + Sync + 'static,
        C: Clone + Send + Sync + 'static,
        S: Clone + Send + Sync + 'static,
    {
        let _ = registrar;
        Ok(())
    }

    /// Runs once after all packages have registered, before serving.
    ///
    /// # Errors
    /// Any error aborts startup.
    fn boot(&self, ctx: &PackageContext) -> Result<(), PackageError> {
        let _ = ctx;
        Ok(())
    }
}

/// Where a package middleware is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiddlewareSlot {
    /// Application-wide middleware applied outside module routes.
    Global,
}

/// Explicit registration surface handed to a package.
///
/// Mirrors the relevant [`RumeBuilder`] methods without exposing the builder's
/// internals. Contributions are recorded in call order.
pub struct PackageRegistrar<'a, E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    package: String,
    version: &'static str,
    builder: &'a mut RumeBuilder<E, C, S>,
}

impl<'a, E, C, S> PackageRegistrar<'a, E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    pub(crate) fn new(
        package: impl Into<String>,
        version: &'static str,
        builder: &'a mut RumeBuilder<E, C, S>,
    ) -> Self {
        Self {
            package: package.into(),
            version,
            builder,
        }
    }

    /// Package name currently registering.
    pub fn package_name(&self) -> &str {
        &self.package
    }

    /// Package version currently registering.
    pub fn package_version(&self) -> &'static str {
        self.version
    }

    /// Registers a module. Duplicate module names fail during application preflight.
    pub fn module(&mut self, module: impl Module) -> &mut Self {
        self.builder.push_module(module);
        self
    }

    /// Registers middleware by alias and marks it for application in `slot`.
    pub fn middleware<F>(&mut self, slot: MiddlewareSlot, name: &str, middleware: F) -> &mut Self
    where
        F: Fn(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>> + Send + Sync + 'static,
    {
        self.builder.register_middleware(name, middleware);
        match slot {
            MiddlewareSlot::Global => {
                self.builder.apply_middleware(name);
            }
        }
        self
    }

    /// Registers a named command/task handler.
    pub fn command<F, Fut, R>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) -> &mut Self
    where
        F: FnOnce(AppContext<E, C, S>) -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoHookResult + 'static,
    {
        self.builder.register_task(name, description, handler);
        self
    }

    /// Alias for [`Self::command`].
    pub fn task<F, Fut, R>(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        handler: F,
    ) -> &mut Self
    where
        F: FnOnce(AppContext<E, C, S>) -> Fut + Send + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoHookResult + 'static,
    {
        self.command(name, description, handler)
    }

    /// Contributes a typed config default.
    ///
    /// `apply` receives the application config only when its type is exactly
    /// `T`; otherwise application construction fails closed. The closure should
    /// use fill-if-missing semantics (`entry(..).or_insert(..)`) so application
    /// configuration always wins.
    pub fn config_default<T, F>(&mut self, apply: F) -> &mut Self
    where
        T: 'static,
        F: Fn(&mut T) + Send + Sync + 'static,
    {
        self.builder.push_config_default(PackageConfigDefault {
            package: self.package.clone(),
            expected_type: type_name::<T>(),
            apply: Box::new(move |any: &mut dyn Any| match any.downcast_mut::<T>() {
                Some(config) => {
                    apply(config);
                    true
                }
                None => false,
            }),
        });
        self
    }

    /// Registers a health check owned by this package.
    ///
    /// # Errors
    /// Returns [`PackageError::DuplicateHealthCheck`] when the name is taken.
    pub fn health_check(
        &mut self,
        check: impl HealthCheck + 'static,
    ) -> Result<&mut Self, PackageError> {
        let name = check.name().to_string();
        self.builder
            .health_checks_mut()
            .try_add(check)
            .map_err(|_| PackageError::DuplicateHealthCheck {
                package: self.package.clone(),
                name,
            })?;
        Ok(self)
    }
}

impl<E, C, S> fmt::Debug for PackageRegistrar<'_, E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackageRegistrar")
            .field("package", &self.package)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// Erased config default function applied to the application config at build time.
pub(crate) type ConfigDefaultFn = dyn Fn(&mut dyn Any) -> bool + Send + Sync;

/// Erased config default stored on the builder until router construction.
pub(crate) struct PackageConfigDefault {
    pub(crate) package: String,
    pub(crate) expected_type: &'static str,
    pub(crate) apply: Box<ConfigDefaultFn>,
}

/// Erased package boot hook stored on the builder.
pub(crate) type PackageBoot = Box<dyn FnOnce(PackageContext) -> Result<(), PackageError> + Send>;

/// Convenience: an `Arc`-shared package value usable as a `RumePackage`.
impl<T: RumePackage> RumePackage for Arc<T> {
    fn name(&self) -> &'static str {
        (**self).name()
    }

    fn version(&self) -> &'static str {
        (**self).version()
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
        (**self).register(registrar)
    }

    fn boot(&self, ctx: &PackageContext) -> Result<(), PackageError> {
        (**self).boot(ctx)
    }
}

#[cfg(test)]
mod tests;
