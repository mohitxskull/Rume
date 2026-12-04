//! Route entries.

use serde::{Deserialize, Serialize};

/// Authentication requirement metadata for a route, when known.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteAuth {
    /// The framework cannot infer the requirement.
    #[default]
    Unknown,
    /// No authentication.
    None,
    /// Authentication is optional.
    Optional,
    /// Authentication is required.
    Required,
}

/// A validated route parameter and its matcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteParam {
    /// Parameter name as written in the path.
    pub name: String,
    /// Matcher kind (`number`, `uuid`, `slug`), when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
}

impl RouteParam {
    /// Creates a parameter with no declared matcher.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            matcher: None,
        }
    }

    /// Attaches a matcher kind.
    pub fn with_matcher(mut self, matcher: impl Into<String>) -> Self {
        self.matcher = Some(matcher.into());
        self
    }
}

/// A registered HTTP route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteEntry {
    /// Optional route name used by URL generation and codegen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// HTTP method (`GET`, `POST`, ...).
    pub method: String,
    /// Route path template.
    pub path: String,
    /// Path parameters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<RouteParam>,
    /// OpenAPI request schema, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_schema: Option<serde_json::Value>,
    /// Owning module, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// Authentication requirement, when known.
    #[serde(default)]
    pub auth: RouteAuth,
}

impl RouteEntry {
    /// Creates a route entry from a method and path.
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            name: None,
            method: method.into(),
            path: path.into(),
            params: Vec::new(),
            request_schema: None,
            module: None,
            auth: RouteAuth::Unknown,
        }
    }

    /// Sets the route name.
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Adds a path parameter.
    pub fn param(mut self, param: RouteParam) -> Self {
        self.params.push(param);
        self
    }

    /// Sets the request schema.
    pub fn with_request_schema(mut self, schema: serde_json::Value) -> Self {
        self.request_schema = Some(schema);
        self
    }

    /// Sets the owning module.
    pub fn in_module(mut self, module: impl Into<String>) -> Self {
        self.module = Some(module.into());
        self
    }

    /// Sets the authentication requirement.
    pub fn with_auth(mut self, auth: RouteAuth) -> Self {
        self.auth = auth;
        self
    }
}
