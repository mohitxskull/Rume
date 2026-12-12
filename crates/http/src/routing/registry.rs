//! Route information and registry.
//!
//! Provides [`RouteInfo`] and the application-scoped [`RouteRegistry`] used
//! by [`crate::routing::RouteSpec`] and [`crate::routing::Router`] when routes
//! are mounted.

use axum::http::Method;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::routing::matchers::Matcher;

mod method_serde {
    use super::*;

    pub fn serialize<S>(method: &Method, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(method.as_str())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Method, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Method::from_bytes(s.as_bytes()).map_err(serde::de::Error::custom)
    }
}

/// Information about a registered route (for `rume list:routes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteInfo {
    /// HTTP method.
    #[serde(with = "method_serde")]
    pub method: Method,
    /// Route path template.
    pub path: String,
    /// Optional route name.
    pub name: Option<String>,
    /// Path parameter names.
    pub params: Vec<String>,
    /// Parameter matchers.
    #[serde(default)]
    pub matchers: Vec<(String, Matcher)>,
    /// Optional request body schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_schema: Option<crate::openapi::spec::OpenApiSchema>,
}

impl RouteInfo {
    /// Synthetic method token recorded for opaque [`axum::routing::MethodRouter`]
    /// registrations (`Router::route()` / `RumeBuilder::route()`) whose specific
    /// HTTP methods cannot be inspected at runtime.
    pub const UNKNOWN_METHOD: &'static str = "UNKNOWN";

    /// Returns the [`Method`] token used for opaque `MethodRouter` registrations.
    pub fn unknown_method() -> Method {
        Method::from_bytes(Self::UNKNOWN_METHOD.as_bytes()).unwrap_or(Method::GET)
    }

    /// Returns `true` if this route's HTTP method is opaque (registered via
    /// `route()` rather than a method-specific helper, `.any()`, or `.route_service()`).
    pub fn is_unknown_method(&self) -> bool {
        self.method.as_str() == Self::UNKNOWN_METHOD
    }

    /// Create a new `RouteInfo` without matchers.
    pub fn new(
        method: Method,
        path: impl Into<String>,
        name: Option<String>,
        params: Vec<String>,
    ) -> Self {
        Self {
            method,
            path: path.into(),
            name,
            params,
            matchers: Vec::new(),
            request_schema: None,
        }
    }

    /// Attach declared parameter matchers.
    pub fn with_matchers(mut self, matchers: Vec<(String, Matcher)>) -> Self {
        self.matchers = matchers;
        self
    }

    /// Attach an OpenAPI request schema.
    pub fn with_request_schema(mut self, schema: crate::openapi::spec::OpenApiSchema) -> Self {
        self.request_schema = Some(schema);
        self
    }
}

/// Application-scoped route registry. Each Rume application owns its own
/// registry; route metadata is tied to the application that registered it,
/// not to a process-global singleton.
///
/// ```
/// use axum::http::Method;
/// use rume_http::routing::{RouteInfo, RouteRegistry};
///
/// let mut registry = RouteRegistry::new();
/// registry.register(RouteInfo {
///     method: Method::GET,
///     path: "/users/{id}".into(),
///     name: Some("users.show".into()),
///     params: vec!["id".into()],
///     matchers: vec![],
///     request_schema: None,
/// });
/// assert_eq!(registry.len(), 1);
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRegistry {
    routes: Vec<RouteInfo>,
}

/// Shared handle to the application's route registry.
///
/// `AppContext` and `Router` must hold the *same* handle, so metadata recorded
/// while mounting a route is visible to the running application and to the
/// OpenAPI document without manual synchronization.
pub type SharedRouteRegistry = std::sync::Arc<parking_lot::RwLock<RouteRegistry>>;

/// Creates an empty shared route registry.
pub fn shared_route_registry() -> SharedRouteRegistry {
    std::sync::Arc::new(parking_lot::RwLock::new(RouteRegistry::new()))
}

/// Two routes registered for the same method and path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteConflict {
    /// HTTP method.
    pub method: axum::http::Method,
    /// Route path.
    pub path: String,
}

impl std::fmt::Display for RouteConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "duplicate route {} {}", self.method, self.path)
    }
}

impl std::error::Error for RouteConflict {}

impl RouteRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a route.
    pub fn register(&mut self, info: RouteInfo) {
        self.routes.push(info);
    }

    /// Registers a route, rejecting a duplicate method + path.
    ///
    /// Prefer this over [`Self::register`] at composition points: a duplicate
    /// means two modules mounted the same endpoint and the OpenAPI document
    /// would silently describe only one of them.
    pub fn try_register(&mut self, info: RouteInfo) -> Result<(), RouteConflict> {
        if self
            .routes
            .iter()
            .any(|existing| existing.method == info.method && existing.path == info.path)
        {
            return Err(RouteConflict {
                method: info.method,
                path: info.path,
            });
        }
        self.routes.push(info);
        Ok(())
    }

    /// Append all routes from another registry, rejecting conflicts.
    ///
    /// # Panics
    ///
    /// Panics on a duplicate method + path: merging two routers that both serve
    /// the same endpoint is already a panic in Axum.
    pub fn extend(&mut self, other: RouteRegistry) {
        for route in other.routes {
            self.try_register(route)
                .unwrap_or_else(|conflict| panic!("{conflict}: endpoint mounted twice"));
        }
    }

    /// Return all registered routes.
    pub fn routes(&self) -> &[RouteInfo] {
        &self.routes
    }

    /// Number of registered routes.
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// Remove all registered routes.
    pub fn clear(&mut self) {
        self.routes.clear();
    }

    /// Generate an OpenAPI v3.1 document reflecting all routes in this registry.
    pub fn to_openapi(&self, info: crate::openapi::OpenApiInfo) -> crate::openapi::OpenApiSpec {
        crate::openapi::generate_openapi(self, info)
    }
}

impl crate::openapi::OpenApiRoute for RouteInfo {
    fn method(&self) -> &Method {
        &self.method
    }

    fn path(&self) -> &str {
        &self.path
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn params(&self) -> &[String] {
        &self.params
    }

    fn param_kind(&self, param: &str) -> Option<crate::openapi::OpenApiParamKind> {
        self.matchers
            .iter()
            .find(|(p, _)| p == param)
            .map(|(_, matcher)| match matcher {
                Matcher::Number => crate::openapi::OpenApiParamKind::Number,
                Matcher::Uuid => crate::openapi::OpenApiParamKind::Uuid,
                Matcher::Slug => crate::openapi::OpenApiParamKind::Slug,
            })
    }

    fn request_schema(&self) -> Option<&crate::openapi::OpenApiSchema> {
        self.request_schema.as_ref()
    }
}

impl crate::openapi::OpenApiRouteSource for RouteRegistry {
    type Route = RouteInfo;

    fn openapi_routes(&self) -> &[Self::Route] {
        &self.routes
    }
}

/// Extract path parameter names from a route template string (e.g. `/{id}`, `/{*rest}`, or `/:id`).
pub fn extract_path_params(path: &str) -> Vec<String> {
    let mut params = Vec::new();
    for segment in path.split('/') {
        let segment = segment.trim();
        if segment.starts_with('{') && segment.ends_with('}') && segment.len() > 2 {
            let inner = &segment[1..segment.len() - 1];
            // Why: Axum 0.8 wildcard captures (`/{*rest}`) expose the capture name without `*`.
            let name = inner.strip_prefix('*').unwrap_or(inner);
            if !name.is_empty() {
                params.push(name.to_string());
            }
        } else if let Some(stripped) = segment.strip_prefix(':').filter(|s| !s.is_empty()) {
            params.push(stripped.to_string());
        }
    }
    params
}

/// Join a prefix and path with exactly one `/` separator.
///
/// Handles leading/trailing slashes on both sides so that
/// `join_path("/api/", "/users")` → `/api/users`,
/// `join_path("api", "users")` → `/api/users`, and
/// `join_path("", "/users")` → `/users`.
pub fn join_path(prefix: &str, path: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    match (prefix.is_empty(), path.is_empty()) {
        (true, true) => "/".to_string(),
        (true, false) => format!("/{path}"),
        (false, true) => {
            if prefix.starts_with('/') {
                prefix.to_string()
            } else {
                format!("/{prefix}")
            }
        }
        (false, false) => {
            if prefix.starts_with('/') {
                format!("{prefix}/{path}")
            } else {
                format!("/{prefix}/{path}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_registry_register_and_list() {
        let mut registry = RouteRegistry::new();
        assert!(registry.is_empty());

        registry.register(RouteInfo {
            method: Method::GET,
            path: "/users".to_string(),
            name: Some("users.index".to_string()),
            params: vec![],
            matchers: vec![],
            request_schema: None,
        });
        registry.register(RouteInfo {
            method: Method::POST,
            path: "/users".to_string(),
            name: Some("users.create".to_string()),
            params: vec![],
            matchers: vec![],
            request_schema: None,
        });

        assert_eq!(registry.len(), 2);
        let routes = registry.routes();
        assert_eq!(routes[0].path, "/users");
        assert_eq!(routes[0].method, Method::GET);
        assert_eq!(routes[1].method, Method::POST);

        registry.clear();
        assert!(registry.is_empty());
    }

    #[test]
    fn extracts_path_parameters() {
        assert_eq!(extract_path_params("/users"), Vec::<String>::new());
        assert_eq!(extract_path_params("/users/{id}"), vec!["id"]);
        assert_eq!(extract_path_params("/users/:id"), vec!["id"]);
        assert_eq!(
            extract_path_params("/orgs/{org_id}/teams/:team_id"),
            vec!["org_id", "team_id"]
        );
    }

    #[test]
    fn joins_paths_cleanly() {
        assert_eq!(join_path("/api/", "/users"), "/api/users");
        assert_eq!(join_path("api", "users"), "/api/users");
        assert_eq!(join_path("", "/users"), "/users");
        assert_eq!(join_path("/v1", ""), "/v1");
    }

    #[test]
    fn try_register_rejects_duplicate_method_and_path() {
        let route = || RouteInfo {
            method: axum::http::Method::GET,
            path: "/items".to_string(),
            name: None,
            params: Vec::new(),
            matchers: Vec::new(),
            request_schema: None,
        };
        let mut registry = RouteRegistry::new();
        registry.try_register(route()).expect("first registration");
        let conflict = registry.try_register(route()).expect_err("duplicate");
        assert_eq!(conflict.to_string(), "duplicate route GET /items");
        assert_eq!(registry.len(), 1);
    }
}
