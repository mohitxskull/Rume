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
use rume_data::persistence::migration::Migrator;
use rume_http::routing::HealthCheck;
#[cfg(feature = "static-embed")]
use rume_http::static_files::{EmbeddedAssetsConfig, RustEmbed};

use crate::app::builder::{IntoHookResult, RumeBuilder};
use crate::app::context::AppContext;
use crate::app::paths::ProjectPaths;
use crate::app::state::{Availability, Lifecycle};
use crate::module::Module;
use crate::service::ServiceRegistry;

/// Rume framework version this build was compiled against.
pub const RUME_VERSION: &str = env!("CARGO_PKG_VERSION");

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
    /// Two packages registered the same migration identifier.
    DuplicateMigration {
        /// Package that attempted the duplicate registration.
        package: String,
        /// Conflicting migration identifier.
        id: String,
    },
    /// A package asset namespace is empty or contains a forbidden character.
    InvalidAssetNamespace {
        /// Package that registered the namespace.
        package: String,
        /// Rejected namespace.
        namespace: String,
        /// Explanation of the rejection.
        reason: &'static str,
    },
    /// Two packages registered the same asset namespace.
    DuplicateAssetNamespace {
        /// Package that attempted the duplicate registration.
        package: String,
        /// Conflicting namespace.
        namespace: String,
        /// Package that already owns the namespace.
        existing_package: String,
    },
    /// Package assets collide with an application or module route.
    AssetRouteCollision {
        /// Package that owns the assets.
        package: String,
        /// Asset namespace.
        namespace: String,
        /// Conflicting route path.
        path: String,
    },
    /// A package with the same name is already installed.
    DuplicatePackage {
        /// Conflicting package name.
        package: String,
    },
    /// A package was built against an incompatible Rume version.
    IncompatibleRumeVersion {
        /// Package that declared the requirement.
        package: String,
        /// Declared version requirement.
        required: String,
        /// Rume version this application was built with.
        actual: &'static str,
    },
    /// A package declared a version requirement that cannot be parsed.
    InvalidRumeVersionRequirement {
        /// Package that declared the requirement.
        package: String,
        /// Declared version requirement.
        requirement: String,
        /// Explanation of the parse failure.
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
            Self::DuplicateMigration { package, id } => {
                write!(
                    f,
                    "package '{package}' registered duplicate migration '{id}'"
                )
            }
            Self::InvalidAssetNamespace {
                package,
                namespace,
                reason,
            } => write!(
                f,
                "package '{package}' registered invalid asset namespace '{namespace}': {reason}"
            ),
            Self::DuplicateAssetNamespace {
                package,
                namespace,
                existing_package,
            } => write!(
                f,
                "package '{package}' registered asset namespace '{namespace}' already owned by '{existing_package}'"
            ),
            Self::AssetRouteCollision {
                package,
                namespace,
                path,
            } => write!(
                f,
                "package '{package}' asset namespace '{namespace}' collides with route '{path}'"
            ),
            Self::DuplicatePackage { package } => {
                write!(f, "package '{package}' is already installed")
            }
            Self::IncompatibleRumeVersion {
                package,
                required,
                actual,
            } => write!(
                f,
                "package '{package}' requires Rume '{required}', but this application runs Rume '{actual}'"
            ),
            Self::InvalidRumeVersionRequirement {
                package,
                requirement,
                message,
            } => write!(
                f,
                "package '{package}' declared invalid Rume version requirement '{requirement}': {message}"
            ),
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
    ///
    /// ```
    /// use rume_app::package::RumePackage;
    ///
    /// struct Audit;
    ///
    /// impl RumePackage for Audit {
    ///     fn name(&self) -> &'static str {
    ///         "audit"
    ///     }
    ///
    ///     fn version(&self) -> &'static str {
    ///         "0.1.0"
    ///     }
    /// }
    ///
    /// assert_eq!(Audit.name(), "audit");
    /// ```
    fn name(&self) -> &'static str;

    /// Package version.
    fn version(&self) -> &'static str;

    /// Rume version requirement this package was built against (e.g. `^0.1.0`).
    ///
    /// `None` opts out of the check. `RumeBuilder` validates the requirement
    /// against [`RUME_VERSION`] when the package is installed and fails closed
    /// on a mismatch or an unparseable requirement.
    fn rume_version_req(&self) -> Option<&'static str> {
        None
    }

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

    /// Registers package migrations in the order declared by `migrations`.
    ///
    /// Migrations are collected on the builder and exposed through
    /// [`RumeBuilder::package_migrations`]; the application owns the database
    /// lifecycle and decides when to run them. Installation order is preserved.
    ///
    /// # Errors
    /// Returns [`PackageError::DuplicateMigration`] when a migration identifier
    /// was already registered by this package or another installed package.
    pub fn migration(&mut self, migrations: Migrator) -> Result<&mut Self, PackageError> {
        let mut seen: std::collections::BTreeSet<String> = self
            .builder
            .package_migration_ids()
            .map(str::to_string)
            .collect();
        for migration in migrations.migrations() {
            if !seen.insert(migration.id.clone()) {
                return Err(PackageError::DuplicateMigration {
                    package: self.package.clone(),
                    id: migration.id.clone(),
                });
            }
        }
        self.builder
            .extend_package_migrations(migrations)
            .map_err(|err| PackageError::DuplicateMigration {
                package: self.package.clone(),
                id: err.id,
            })?;
        Ok(self)
    }

    /// Mounts embedded package assets under `/vendor/<namespace>/...`.
    ///
    /// Asset responses inherit the ETag/`If-None-Match` behavior of
    /// [`rume_http::static_files::embedded_assets_router`].
    ///
    /// # Errors
    /// Returns [`PackageError::InvalidAssetNamespace`] for an unsafe namespace
    /// or [`PackageError::DuplicateAssetNamespace`] when another package
    /// already owns it.
    #[cfg(feature = "static-embed")]
    pub fn assets<A>(&mut self, namespace: &str) -> Result<&mut Self, PackageError>
    where
        A: RustEmbed + Send + Sync + 'static,
    {
        self.assets_with_config::<A>(namespace, EmbeddedAssetsConfig::new())
    }

    /// Mounts embedded package assets with an explicit
    /// [`EmbeddedAssetsConfig`] (SPA fallback and cache-control).
    ///
    /// # Errors
    /// See [`Self::assets`].
    #[cfg(feature = "static-embed")]
    pub fn assets_with_config<A>(
        &mut self,
        namespace: &str,
        config: EmbeddedAssetsConfig,
    ) -> Result<&mut Self, PackageError>
    where
        A: RustEmbed + Send + Sync + 'static,
    {
        validate_asset_namespace(namespace).map_err(|reason| {
            PackageError::InvalidAssetNamespace {
                package: self.package.clone(),
                namespace: namespace.to_string(),
                reason,
            }
        })?;
        let existing_package = self
            .builder
            .package_asset_namespace_owner(namespace)
            .map(str::to_string);
        if let Some(existing_package) = existing_package {
            return Err(PackageError::DuplicateAssetNamespace {
                package: self.package.clone(),
                namespace: namespace.to_string(),
                existing_package,
            });
        }
        self.builder
            .push_package_assets::<A>(&self.package, namespace, config);
        Ok(self)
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

/// Validates a package asset namespace before it is used as a URL path segment.
#[cfg(feature = "static-embed")]
pub(crate) fn validate_asset_namespace(namespace: &str) -> Result<(), &'static str> {
    if namespace.is_empty() {
        return Err("namespace must not be empty");
    }
    if namespace.chars().any(char::is_control) {
        return Err("namespace must not contain control characters");
    }
    if namespace.contains("..") {
        return Err("namespace must not contain '..'");
    }
    if namespace.contains('/') {
        return Err("namespace must not contain '/'");
    }
    if namespace.contains('\\') {
        return Err("namespace must not contain '\\'");
    }
    if namespace
        .chars()
        .any(|c| matches!(c, '{' | '}' | '*' | ':' | '?' | '#'))
    {
        return Err("namespace must not contain route syntax characters");
    }
    Ok(())
}

/// Parsed Rume version with optional minor/patch components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
}

fn parse_version(input: &str) -> Option<ParsedVersion> {
    let mut parts = input.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(part) => Some(part.parse().ok()?),
        None => None,
    };
    let patch = match parts.next() {
        Some(part) => Some(part.parse().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedVersion {
        major,
        minor,
        patch,
    })
}

fn exact_version_matches(required: ParsedVersion, current: ParsedVersion) -> bool {
    current.major == required.major
        && required
            .minor
            .is_none_or(|minor| current.minor == Some(minor))
        && required
            .patch
            .is_none_or(|patch| current.patch == Some(patch))
}

fn caret_version_matches(required: ParsedVersion, current: ParsedVersion) -> bool {
    if required.major > 0 {
        return current.major == required.major
            && (current.minor.unwrap_or(0), current.patch.unwrap_or(0))
                >= (required.minor.unwrap_or(0), required.patch.unwrap_or(0));
    }
    match (required.minor, required.patch) {
        // `^0.0.patch` only admits that exact patch.
        (Some(0), Some(patch)) => {
            current.major == 0 && current.minor == Some(0) && current.patch.unwrap_or(0) == patch
        }
        // `^0.minor[.patch]` admits later patches in the same minor.
        (Some(minor), patch) => {
            current.major == 0
                && current.minor == Some(minor)
                && current.patch.unwrap_or(0) >= patch.unwrap_or(0)
        }
        // `^0` admits any pre-1.0 version.
        (None, _) => current.major == 0,
    }
}

/// Checks a package's Rume version requirement against the compiled version.
///
/// Supports exact requirements (`0.1`, `0.1.0`, `=0.1.0`) and caret
/// requirements (`^0.1.0`). No external semver crate is used.
pub(crate) fn rume_version_matches(requirement: &str, actual: &str) -> Result<bool, String> {
    let requirement = requirement.trim();
    if requirement.is_empty() {
        return Err("requirement must not be empty".to_string());
    }
    let (caret, rest) = if let Some(rest) = requirement.strip_prefix('^') {
        (true, rest.trim())
    } else if let Some(rest) = requirement.strip_prefix('=') {
        (false, rest.trim())
    } else {
        (false, requirement)
    };
    if rest.is_empty() {
        return Err("requirement is missing a version".to_string());
    }
    if matches!(rest.chars().next(), Some('<' | '>' | '~' | '*' | '^' | '=')) {
        return Err(format!("unsupported version operator in '{requirement}'"));
    }
    let required = parse_version(rest).ok_or_else(|| format!("'{rest}' is not a valid version"))?;
    let current = parse_version(actual)
        .ok_or_else(|| format!("compiled Rume version '{actual}' is invalid"))?;
    Ok(if caret {
        caret_version_matches(required, current)
    } else {
        exact_version_matches(required, current)
    })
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

    fn rume_version_req(&self) -> Option<&'static str> {
        (**self).rume_version_req()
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
