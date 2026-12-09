//! Typed module service bindings.
//!
//! A service binding is an explicit value registered on the application
//! builder: the call site depends only on an object-safe API trait, never on
//! the transport that implements it. The registry is a plain map from the
//! trait object's [`TypeId`] to the bound implementation — there is no global
//! registry, runtime lookup by string, or hidden container.
//!
//! In-process dispatch is the registry itself: [`ServiceRegistry::get`]
//! returns the exact `Arc<dyn Api>` that was bound. Remote transports implement
//! the same trait (see `rume_http::client::service` for the HTTP adapter).
//!
//! # Contract style
//!
//! API traits are object-safe by construction: methods return
//! [`ServiceFuture`] instead of using `async fn`.
//!
//! ```
//! use rume_app::service::{ServiceFuture, ServiceRegistry};
//! use rume_foundation::AppError;
//! use std::sync::Arc;
//!
//! #[derive(Debug, PartialEq)]
//! struct Order(u64);
//!
//! trait OrdersApi: Send + Sync + 'static {
//!     fn get_order(&self, id: u64) -> ServiceFuture<'_, Result<Order, AppError>>;
//! }
//!
//! struct InProcessOrders;
//!
//! impl OrdersApi for InProcessOrders {
//!     fn get_order(&self, id: u64) -> ServiceFuture<'_, Result<Order, AppError>> {
//!         Box::pin(async move { Ok(Order(id)) })
//!     }
//! }
//!
//! # async fn dispatch() {
//! let mut registry = ServiceRegistry::new();
//! registry
//!     .register::<dyn OrdersApi>(Arc::new(InProcessOrders))
//!     .expect("explicit binding");
//! let api = registry.get::<dyn OrdersApi>().expect("bound service");
//! assert_eq!(api.get_order(7).await.unwrap(), Order(7));
//! # }
//! ```
//!
//! # gRPC
//!
//! `rume_grpc::GrpcTransport` implements the same propagation and error-mapping
//! contract over tonic; bind its client adapter for an API trait like any other
//! implementation.

use std::any::{Any, TypeId, type_name};
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// Boxed future returned by object-safe service API methods.
pub type ServiceFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Errors produced when binding or resolving a typed service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    /// No implementation was bound for the requested API trait.
    Missing {
        /// API trait name.
        service: &'static str,
    },
    /// The same API trait was bound more than once.
    Duplicate {
        /// API trait name.
        service: &'static str,
    },
    /// No implementation exists for the requested transport.
    UnsupportedTransport {
        /// API trait.
        service: &'static str,
        /// Transport name.
        transport: &'static str,
        /// Optional redacted detail.
        detail: Option<String>,
    },
    /// Invalid service configuration.
    Config(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { service } => {
                write!(f, "no service binding registered for '{service}'")
            }
            Self::Duplicate { service } => {
                write!(f, "service '{service}' is bound more than once")
            }
            Self::UnsupportedTransport {
                service,
                transport,
                detail,
            } => {
                write!(f, "service '{service}' has no {transport} transport")?;
                if let Some(detail) = detail {
                    write!(f, " ({detail})")?;
                }
                Ok(())
            }
            Self::Config(detail) => write!(f, "invalid service configuration: {detail}"),
        }
    }
}

impl std::error::Error for ServiceError {}

trait ErasedService: Send + Sync + 'static {
    fn service_type_id(&self) -> TypeId;
    fn service_type_name(&self) -> &'static str;
    fn as_any(&self) -> &dyn Any;
}

/// Type-erased entry holding an `Arc<A>` for an arbitrary (possibly unsized) API trait.
///
/// `ServiceBinding<A>` is itself a sized, `'static` value, so it can be stored
/// as `dyn Any` even when `A` is a trait object. Retrieval downcasts back to
/// `ServiceBinding<A>` without `unsafe` or a global registry.
struct ServiceBinding<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    service: Arc<A>,
}

impl<A> ErasedService for ServiceBinding<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    fn service_type_id(&self) -> TypeId {
        TypeId::of::<A>()
    }

    fn service_type_name(&self) -> &'static str {
        type_name::<A>()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Explicit registry of typed service bindings for one application.
///
/// Cloning a registry shares the same immutable bindings; it never creates a
/// second registry. Bindings are added through [`Self::register`] (normally via
/// `RumeBuilder::bind_service`) and resolved with [`Self::get`].
#[derive(Clone, Default)]
pub struct ServiceRegistry {
    entries: std::collections::BTreeMap<TypeId, Arc<dyn ErasedService>>,
}

impl ServiceRegistry {
    /// Creates an empty service registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds `service` for the API trait `A`.
    ///
    /// ```
    /// use std::sync::Arc;
    ///
    /// use rume_app::service::ServiceRegistry;
    ///
    /// trait Clock: Send + Sync {
    ///     fn now(&self) -> u64;
    /// }
    ///
    /// struct FixedClock;
    ///
    /// impl Clock for FixedClock {
    ///     fn now(&self) -> u64 {
    ///         42
    ///     }
    /// }
    ///
    /// let mut registry = ServiceRegistry::new();
    /// registry
    ///     .register::<dyn Clock>(Arc::new(FixedClock))
    ///     .expect("registered");
    /// let clock = registry.get::<dyn Clock>().expect("clock");
    /// assert_eq!(clock.now(), 42);
    /// ```
    ///
    /// # Errors
    /// Returns [`ServiceError::Duplicate`] when `A` is already bound. Rebinding
    /// is rejected so composition cannot silently replace an explicit choice.
    pub fn register<A>(&mut self, service: Arc<A>) -> Result<(), ServiceError>
    where
        A: ?Sized + Send + Sync + 'static,
    {
        let type_id = TypeId::of::<A>();
        if self.entries.contains_key(&type_id) {
            return Err(ServiceError::Duplicate {
                service: type_name::<A>(),
            });
        }
        self.entries
            .insert(type_id, Arc::new(ServiceBinding::<A> { service }));
        Ok(())
    }

    /// Merges `other` into this registry, keeping existing bindings on conflict.
    ///
    /// Used when a pre-bound context is combined with a caller-supplied one so
    /// composition never silently drops an explicit service binding.
    pub(crate) fn merge_from(&mut self, other: ServiceRegistry) {
        for (type_id, service) in other.entries {
            self.entries.entry(type_id).or_insert(service);
        }
    }

    /// Resolves the implementation bound for the API trait `A`.
    ///
    /// # Errors
    /// Returns [`ServiceError::Missing`] when no implementation was bound.
    pub fn get<A>(&self) -> Result<Arc<A>, ServiceError>
    where
        A: ?Sized + Send + Sync + 'static,
    {
        let entry = self
            .entries
            .get(&TypeId::of::<A>())
            .ok_or(ServiceError::Missing {
                service: type_name::<A>(),
            })?;
        entry
            .as_any()
            .downcast_ref::<ServiceBinding<A>>()
            .map(|binding| Arc::clone(&binding.service))
            .ok_or(ServiceError::Missing {
                service: type_name::<A>(),
            })
    }

    /// Returns `true` when an implementation is bound for `A`.
    pub fn contains<A>(&self) -> bool
    where
        A: ?Sized + Send + Sync + 'static,
    {
        self.entries.contains_key(&TypeId::of::<A>())
    }

    /// Number of bound services.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no services are bound.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Names of all bound API traits, for diagnostics and manifests.
    pub fn bound_services(&self) -> Vec<&'static str> {
        self.entries
            .values()
            .map(|entry| entry.service_type_name())
            .collect()
    }

    /// Asserts that every entry is still internally consistent (defensive check).
    ///
    /// `ServiceRegistry` is constructed only through [`Self::register`], so this
    /// is always `true`; it exists so callers can fail closed if the invariant
    /// is ever violated by a future change.
    pub fn is_consistent(&self) -> bool {
        self.entries
            .iter()
            .all(|(type_id, entry)| entry.service_type_id() == *type_id)
    }
}

impl fmt::Debug for ServiceRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceRegistry")
            .field("services", &self.bound_services())
            .finish()
    }
}

/// In-process transport wrapper around a bound API implementation.
///
/// Dispatches directly to the wrapped implementation; no serialization,
/// network, or shared mutable state is involved.
pub struct InProcess<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    service: Arc<A>,
}

impl<A> InProcess<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    /// Wraps an in-process implementation.
    pub fn new(service: Arc<A>) -> Self {
        Self { service }
    }

    /// Returns the wrapped implementation.
    pub fn service(&self) -> Arc<A> {
        Arc::clone(&self.service)
    }
}

impl<A> Clone for InProcess<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            service: Arc::clone(&self.service),
        }
    }
}

impl<A> Deref for InProcess<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    type Target = A;

    fn deref(&self) -> &Self::Target {
        &self.service
    }
}

impl<A> fmt::Debug for InProcess<A>
where
    A: ?Sized + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InProcess")
            .field("service", &type_name::<A>())
            .finish()
    }
}

#[cfg(any(test, feature = "http-client"))]
mod config;
#[cfg(any(test, feature = "http-client"))]
pub use config::{
    GrpcServiceConfig, ServiceConfig, ServiceConfigError, ServiceFactory, ServiceTransport,
};
#[cfg(test)]
mod tests;
