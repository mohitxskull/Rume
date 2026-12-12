//! Middleware context forwarded into GraphQL resolvers.

/// Request-scoped Axum extensions made available to GraphQL resolvers.
///
/// Resolvers read any middleware context through [`RequestContext::get`], so a
/// new context type reaches GraphQL without editing a fixed allowlist in the
/// handler:
///
/// ```
/// use rume_graphql::RequestContext;
///
/// #[derive(Clone)]
/// struct CurrentRegion(&'static str);
///
/// let mut extensions = axum::http::Extensions::new();
/// extensions.insert(CurrentRegion("eu-west"));
/// let context = RequestContext::new(extensions);
///
/// assert_eq!(
///     context.get::<CurrentRegion>().map(|region| region.0),
///     Some("eu-west")
/// );
/// ```
#[derive(Clone, Debug, Default)]
pub struct RequestContext {
    extensions: axum::http::Extensions,
}

impl RequestContext {
    /// Wraps the request's extensions.
    pub fn new(extensions: axum::http::Extensions) -> Self {
        Self { extensions }
    }

    /// Clones the extension of type `T`, if the request carried one.
    pub fn get<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.extensions.get::<T>().cloned()
    }

    /// Whether the request carried an extension of type `T`.
    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        self.extensions.get::<T>().is_some()
    }
}
