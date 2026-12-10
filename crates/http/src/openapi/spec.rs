//! OpenAPI specification data structures and generator.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Parameter constraint kind used to infer OpenAPI parameter schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenApiParamKind {
    /// Integer or floating-point parameter.
    Number,
    /// UUID string parameter.
    Uuid,
    /// URL slug parameter.
    Slug,
}

/// Read-only route metadata needed by [`generate_openapi`].
pub trait OpenApiRoute {
    /// HTTP method for this route.
    fn method(&self) -> &axum::http::Method;
    /// Route path template (e.g. `"/users/{id}"`).
    fn path(&self) -> &str;
    /// Optional route name / operation ID.
    fn name(&self) -> Option<&str>;
    /// Path parameter names extracted from the route path.
    fn params(&self) -> &[String];
    /// Optional parameter constraint kind for `param`.
    fn param_kind(&self, param: &str) -> Option<OpenApiParamKind>;
    /// Optional request body schema.
    fn request_schema(&self) -> Option<&OpenApiSchema>;
}

/// Source of route metadata for [`generate_openapi`].
pub trait OpenApiRouteSource {
    /// Concrete route metadata type.
    type Route: OpenApiRoute;

    /// Returns all routes to include in the OpenAPI document.
    fn openapi_routes(&self) -> &[Self::Route];
}

impl<T: OpenApiRoute> OpenApiRouteSource for [T] {
    type Route = T;

    fn openapi_routes(&self) -> &[Self::Route] {
        self
    }
}

impl<T: OpenApiRoute> OpenApiRouteSource for Vec<T> {
    type Route = T;

    fn openapi_routes(&self) -> &[Self::Route] {
        self.as_slice()
    }
}

/// API metadata for the OpenAPI document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenApiInfo {
    /// Title of the API.
    pub title: String,
    /// API version string (e.g. "1.0.0").
    pub version: String,
    /// Optional human-readable description of the API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl OpenApiInfo {
    /// Creates a new OpenAPI info block.
    pub fn new(title: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            version: version.into(),
            description: None,
        }
    }

    /// Sets the description.
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }
}

/// Parameter location in an HTTP request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenApiParameterIn {
    /// Path parameter.
    Path,
    /// Query parameter.
    Query,
    /// Header parameter.
    Header,
    /// Cookie parameter.
    Cookie,
}

/// JSON Schema representation for parameter types and request/response payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OpenApiSchema {
    /// JSON Schema type (`string`, `integer`, `object`, ...).
    pub r#type: String,
    /// Optional format hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Optional regular expression pattern.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Optional minimum string length.
    #[serde(skip_serializing_if = "Option::is_none", rename = "minLength")]
    pub min_length: Option<usize>,
    /// Optional maximum string length.
    #[serde(skip_serializing_if = "Option::is_none", rename = "maxLength")]
    pub max_length: Option<usize>,
    /// Optional numeric minimum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<i64>,
    /// Optional numeric maximum.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maximum: Option<i64>,
    /// Object properties.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<BTreeMap<String, OpenApiSchema>>,
    /// Names of required properties.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
    /// Item schema for arrays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Box<OpenApiSchema>>,
}

impl OpenApiSchema {
    /// A string schema.
    pub fn string() -> Self {
        Self {
            r#type: "string".into(),
            ..Default::default()
        }
    }

    /// An integer schema (`int64`).
    pub fn integer() -> Self {
        Self {
            r#type: "integer".into(),
            format: Some("int64".into()),
            ..Default::default()
        }
    }

    /// A number schema.
    pub fn number() -> Self {
        Self {
            r#type: "number".into(),
            ..Default::default()
        }
    }

    /// A boolean schema.
    pub fn boolean() -> Self {
        Self {
            r#type: "boolean".into(),
            ..Default::default()
        }
    }

    /// An object schema.
    pub fn object() -> Self {
        Self {
            r#type: "object".into(),
            ..Default::default()
        }
    }

    /// A UUID string schema.
    pub fn uuid() -> Self {
        Self {
            r#type: "string".into(),
            format: Some("uuid".into()),
            ..Default::default()
        }
    }

    /// An array schema with the given item schema.
    pub fn array(items: OpenApiSchema) -> Self {
        Self {
            r#type: "array".into(),
            items: Some(Box::new(items)),
            ..Default::default()
        }
    }

    /// Sets the minimum length.
    pub fn with_min_length(mut self, min: usize) -> Self {
        self.min_length = Some(min);
        self
    }

    /// Sets the maximum length.
    pub fn with_max_length(mut self, max: usize) -> Self {
        self.max_length = Some(max);
        self
    }

    /// Sets both length bounds.
    pub fn with_range(mut self, min: usize, max: usize) -> Self {
        self.min_length = Some(min);
        self.max_length = Some(max);
        self
    }

    /// Sets the numeric minimum.
    pub fn with_minimum(mut self, min: i64) -> Self {
        self.minimum = Some(min);
        self
    }

    /// Sets the numeric maximum.
    pub fn with_maximum(mut self, max: i64) -> Self {
        self.maximum = Some(max);
        self
    }

    /// Sets the format hint.
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = Some(format.into());
        self
    }

    /// Sets the regular expression pattern.
    pub fn with_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.pattern = Some(pattern.into());
        self
    }

    /// Adds one object property.
    pub fn with_property(mut self, name: impl Into<String>, schema: OpenApiSchema) -> Self {
        let mut props = self.properties.unwrap_or_default();
        props.insert(name.into(), schema);
        self.properties = Some(props);
        self
    }

    /// Adds one required object property.
    pub fn with_required_property(
        mut self,
        name: impl Into<String>,
        schema: OpenApiSchema,
    ) -> Self {
        let name_str = name.into();
        let mut req = self.required.unwrap_or_default();
        if !req.contains(&name_str) {
            req.push(name_str.clone());
        }
        self.required = Some(req);
        self.with_property(name_str, schema)
    }
}

/// Trait for types that can describe their OpenAPI JSON Schema representation,
/// including field constraints and garde validation rules.
pub trait HasOpenApiSchema {
    /// Returns the OpenAPI schema representation.
    fn schema() -> OpenApiSchema;
}

impl HasOpenApiSchema for String {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::string()
    }
}

impl HasOpenApiSchema for &str {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::string()
    }
}

impl HasOpenApiSchema for i8 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer()
    }
}
impl HasOpenApiSchema for i16 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer()
    }
}
impl HasOpenApiSchema for i32 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer()
    }
}
impl HasOpenApiSchema for i64 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer()
    }
}
impl HasOpenApiSchema for isize {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer()
    }
}
impl HasOpenApiSchema for u8 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer().with_minimum(0)
    }
}
impl HasOpenApiSchema for u16 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer().with_minimum(0)
    }
}
impl HasOpenApiSchema for u32 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer().with_minimum(0)
    }
}
impl HasOpenApiSchema for u64 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer().with_minimum(0)
    }
}
impl HasOpenApiSchema for usize {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::integer().with_minimum(0)
    }
}
impl HasOpenApiSchema for f32 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::number()
    }
}
impl HasOpenApiSchema for f64 {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::number()
    }
}
impl HasOpenApiSchema for bool {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::boolean()
    }
}
impl HasOpenApiSchema for uuid::Uuid {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::uuid()
    }
}

impl<T: HasOpenApiSchema> HasOpenApiSchema for Vec<T> {
    fn schema() -> OpenApiSchema {
        OpenApiSchema::array(T::schema())
    }
}

impl<T: HasOpenApiSchema> HasOpenApiSchema for Option<T> {
    fn schema() -> OpenApiSchema {
        T::schema()
    }
}

/// An OpenAPI parameter definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenApiParameter {
    /// Parameter name.
    pub name: String,
    /// Parameter location.
    pub r#in: OpenApiParameterIn,
    /// Whether the parameter is required.
    pub required: bool,
    /// Optional description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Parameter schema.
    pub schema: OpenApiSchema,
}

/// Standard response definitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenApiResponse {
    /// Response description.
    pub description: String,
}

/// Response map keyed by HTTP status code.
pub type OpenApiResponses = BTreeMap<String, OpenApiResponse>;

/// Operation object describing an endpoint and method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct OpenApiOperation {
    /// Unique operation identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// Short summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Operation parameters.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<OpenApiParameter>,
    /// Optional request body schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_body: Option<serde_json::Value>,
    /// Responses by status code.
    pub responses: OpenApiResponses,
}

/// Path item object describing the operations on a single path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OpenApiPathItem {
    /// `GET` operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub get: Option<OpenApiOperation>,
    /// `POST` operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<OpenApiOperation>,
    /// `PUT` operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub put: Option<OpenApiOperation>,
    /// `DELETE` operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete: Option<OpenApiOperation>,
    /// `PATCH` operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<OpenApiOperation>,
}

/// OpenAPI Components object for schemas and security schemes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OpenApiComponents {
    /// Reusable schemas by name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub schemas: BTreeMap<String, serde_json::Value>,
    /// Security schemes by name.
    #[serde(
        rename = "securitySchemes",
        skip_serializing_if = "BTreeMap::is_empty",
        default
    )]
    pub security_schemes: BTreeMap<String, serde_json::Value>,
}

/// Root OpenAPI v3.1 specification document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenApiSpec {
    /// OpenAPI version string.
    pub openapi: String,
    /// API metadata.
    pub info: OpenApiInfo,
    /// Path items by path template.
    pub paths: BTreeMap<String, OpenApiPathItem>,
    /// Optional reusable components.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components: Option<OpenApiComponents>,
}

impl OpenApiSpec {
    /// Serializes this OpenAPI specification into pretty-printed JSON.
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Converts this OpenAPI specification into a `serde_json::Value`.
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// Generates a complete OpenAPI v3.1 document from any [`OpenApiRouteSource`].
pub fn generate_openapi<S: OpenApiRouteSource + ?Sized>(
    source: &S,
    info: OpenApiInfo,
) -> OpenApiSpec {
    let mut paths: BTreeMap<String, OpenApiPathItem> = BTreeMap::new();

    for route in source.openapi_routes() {
        // Standardize path segment-by-segment: convert `:id` to `{id}` without
        // corrupting prefix-sharing segments like `:id_ext` -> `{id}_ext`.
        let route_path = route.path();
        let openapi_path = route_path
            .split('/')
            .map(|seg| {
                if let Some(name) = seg.strip_prefix(':') {
                    format!("{{{name}}}")
                } else {
                    seg.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("/");

        let mut parameters = Vec::new();
        for param in route.params() {
            let schema = if let Some(kind) = route.param_kind(param) {
                match kind {
                    OpenApiParamKind::Number => OpenApiSchema::integer().with_minimum(0),
                    OpenApiParamKind::Uuid => OpenApiSchema::uuid(),
                    OpenApiParamKind::Slug => OpenApiSchema {
                        r#type: "string".into(),
                        format: None,
                        pattern: Some("^[a-zA-Z0-9][a-zA-Z0-9_-]{1,}[a-zA-Z0-9]$".into()),
                        min_length: Some(3),
                        ..Default::default()
                    },
                }
            } else if param.contains("uuid") {
                OpenApiSchema::uuid()
            } else {
                // Why: a name is not a type. `{id}`, `{width}`, `{sidebar}` and
                // `{friday}` all contain "id" but may be UUIDs or strings;
                // only an explicit matcher may make a path param an integer.
                OpenApiSchema::string()
            };

            parameters.push(OpenApiParameter {
                name: param.clone(),
                r#in: OpenApiParameterIn::Path,
                required: true,
                description: None,
                schema,
            });
        }

        let mut responses = BTreeMap::new();
        responses.insert(
            "200".to_string(),
            OpenApiResponse {
                description: "Successful response".to_string(),
            },
        );
        responses.insert(
            "400".to_string(),
            OpenApiResponse {
                description: "Bad Request (RFC 9457 Problem Details)".to_string(),
            },
        );
        responses.insert(
            "422".to_string(),
            OpenApiResponse {
                description: "Validation Failed (RFC 9457 Problem Details)".to_string(),
            },
        );

        let request_body = route.request_schema().map(|schema| {
            serde_json::json!({
                "description": "Request payload",
                "required": true,
                "content": {
                    "application/json": {
                        "schema": schema
                    }
                }
            })
        });

        let operation = OpenApiOperation {
            operation_id: route.name().map(str::to_string),
            summary: route.name().map(str::to_string),
            parameters,
            request_body,
            responses,
        };

        // Why: HEAD/OPTIONS/ANY have no operation here; skipping them keeps
        // empty `{}` path items out of the document.
        let method = route.method().as_str();
        if !matches!(method, "GET" | "POST" | "PUT" | "DELETE" | "PATCH") {
            continue;
        }
        let path_item = paths.entry(openapi_path).or_default();
        match method {
            "GET" => path_item.get = Some(operation),
            "POST" => path_item.post = Some(operation),
            "PUT" => path_item.put = Some(operation),
            "DELETE" => path_item.delete = Some(operation),
            "PATCH" => path_item.patch = Some(operation),
            _ => {}
        }
    }

    let mut schemas = BTreeMap::new();
    schemas.insert(
        "ProblemDetails".to_string(),
        serde_json::json!({
            "type": "object",
            "properties": {
                "type": { "type": "string", "format": "uri" },
                "title": { "type": "string" },
                "status": { "type": "integer" },
                "detail": { "type": "string" },
                "instance": { "type": "string", "format": "uri-reference" },
                "code": { "type": "string" },
                "request_id": { "type": "string" },
                "details": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "field": { "type": "string" },
                            "message": { "type": "string" }
                        }
                    }
                }
            },
            "required": ["title", "status", "code"]
        }),
    );

    let mut security_schemes = BTreeMap::new();
    security_schemes.insert(
        "bearerAuth".to_string(),
        serde_json::json!({
            "type": "http",
            "scheme": "bearer",
            "bearerFormat": "JWT"
        }),
    );
    security_schemes.insert(
        "sessionCookie".to_string(),
        serde_json::json!({
            "type": "apiKey",
            "in": "cookie",
            "name": "rume_session"
        }),
    );
    security_schemes.insert(
        "apiKeyAuth".to_string(),
        serde_json::json!({
            "type": "apiKey",
            "in": "header",
            "name": "X-API-Key"
        }),
    );

    let components = Some(OpenApiComponents {
        schemas,
        security_schemes,
    });

    OpenApiSpec {
        openapi: "3.1.0".to_string(),
        info,
        paths,
        components,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::{RouteRegistry, RouteSpec};

    #[test]
    fn openapi_uses_camelcase_operation_fields_and_segment_colon_conversion() {
        let mut reg = RouteRegistry::new();
        reg.register(
            RouteSpec::post("/users/:id/items/:id_ext")
                .r#as("users.items.create")
                .with_request_schema(OpenApiSchema::string())
                .into_route_info(),
        );
        let spec = generate_openapi(&reg, OpenApiInfo::new("Test", "1.0.0"));
        assert!(spec.paths.contains_key("/users/{id}/items/{id_ext}"));
        let json = spec.to_json_value();
        let op = &json["paths"]["/users/{id}/items/{id_ext}"]["post"];
        assert!(op.get("operationId").is_some());
        assert!(op.get("requestBody").is_some());
        assert!(op.get("operation_id").is_none());
        assert!(op.get("request_body").is_none());
    }

    #[test]
    fn openapi_schema_builders_serialize_camelcase_constraints() {
        let schema = OpenApiSchema::object()
            .with_required_property("id", OpenApiSchema::uuid())
            .with_property(
                "tags",
                OpenApiSchema::array(OpenApiSchema::string().with_min_length(1)),
            )
            .with_range(2, 5)
            .with_minimum(0)
            .with_maximum(10)
            .with_pattern("^x")
            .with_format("custom");

        let json = serde_json::to_value(&schema).unwrap();
        assert_eq!(json["type"], "object");
        assert_eq!(json["required"], serde_json::json!(["id"]));
        assert_eq!(json["properties"]["id"]["format"], "uuid");
        assert_eq!(json["properties"]["tags"]["items"]["minLength"], 1);
        assert_eq!(json["minLength"], 2);
        assert_eq!(json["maxLength"], 5);
        assert_eq!(json["minimum"], 0);
        assert_eq!(json["maximum"], 10);
        assert_eq!(json["pattern"], "^x");
        assert_eq!(json["format"], "custom");
    }

    #[test]
    fn openapi_schema_constructors_cover_every_primitive() {
        let cases = [
            (OpenApiSchema::string(), "string"),
            (OpenApiSchema::integer(), "integer"),
            (OpenApiSchema::number(), "number"),
            (OpenApiSchema::boolean(), "boolean"),
            (OpenApiSchema::object(), "object"),
            (OpenApiSchema::uuid(), "string"),
            (OpenApiSchema::array(OpenApiSchema::number()), "array"),
        ];
        for (schema, expected_type) in cases {
            assert_eq!(schema.r#type, expected_type);
        }
        assert_eq!(OpenApiSchema::integer().format.as_deref(), Some("int64"));
        assert_eq!(OpenApiSchema::uuid().format.as_deref(), Some("uuid"));
        assert_eq!(
            OpenApiSchema::array(OpenApiSchema::boolean())
                .items
                .unwrap()
                .r#type,
            "boolean"
        );
    }

    #[test]
    fn openapi_spec_round_trips_and_omits_empty_optional_sections() {
        let spec = OpenApiSpec {
            openapi: "3.1.0".to_string(),
            info: OpenApiInfo::new("Test", "1.0.0"),
            paths: BTreeMap::new(),
            components: None,
        };
        let json = spec.to_json_value();
        assert_eq!(json["openapi"], "3.1.0");
        assert!(json.get("components").is_none());
        assert!(json["info"].get("description").is_none());

        let rendered = spec.to_json_string().unwrap();
        let parsed: OpenApiSpec = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed, spec);
    }

    #[test]
    fn openapi_parameter_schemas_follow_declared_matchers_and_name_heuristics() {
        use crate::routing::Matcher;

        let mut reg = RouteRegistry::new();
        reg.register(
            RouteSpec::get("/things/:id/:uid/:slug/:uuidish/:countish/:other")
                .where_param("id", Matcher::Number)
                .where_param("uid", Matcher::Uuid)
                .where_param("slug", Matcher::Slug)
                .into_route_info(),
        );
        let spec = generate_openapi(&reg, OpenApiInfo::new("Test", "1.0.0"));
        let path = &spec.paths["/things/{id}/{uid}/{slug}/{uuidish}/{countish}/{other}"];
        let params: BTreeMap<_, _> = path
            .get
            .as_ref()
            .unwrap()
            .parameters
            .iter()
            .map(|p| (p.name.as_str(), &p.schema))
            .collect();

        assert_eq!(params["id"].r#type, "integer");
        assert_eq!(params["id"].minimum, Some(0));
        assert_eq!(params["uid"].format.as_deref(), Some("uuid"));
        assert_eq!(params["slug"].min_length, Some(3));
        assert!(params["slug"].pattern.is_some());
        assert_eq!(params["uuidish"].format.as_deref(), Some("uuid"));
        // A name heuristic ("count", "id") must never imply an integer type.
        assert_eq!(params["countish"].r#type, "string");
        assert_eq!(params["other"].r#type, "string");
    }

    #[test]
    fn openapi_generation_populates_every_http_method_on_a_shared_path() {
        let mut reg = RouteRegistry::new();
        reg.register(RouteSpec::get("/multi").into_route_info());
        reg.register(RouteSpec::post("/multi").into_route_info());
        reg.register(RouteSpec::put("/multi").into_route_info());
        reg.register(RouteSpec::delete("/multi").into_route_info());
        reg.register(RouteSpec::patch("/multi").into_route_info());

        let spec = generate_openapi(&reg, OpenApiInfo::new("Test", "1.0.0"));
        let item = &spec.paths["/multi"];
        assert!(item.get.is_some());
        assert!(item.post.is_some());
        assert!(item.put.is_some());
        assert!(item.delete.is_some());
        assert!(item.patch.is_some());
    }

    #[test]
    fn openapi_generation_emits_problem_details_and_security_components() {
        let mut reg = RouteRegistry::new();
        let without_routes = generate_openapi(&reg, OpenApiInfo::new("Test", "1.0.0"));
        assert!(without_routes.paths.is_empty());

        reg.register(
            RouteSpec::get("/users/:id")
                .with_request_schema(OpenApiSchema::string())
                .into_route_info(),
        );
        let spec = generate_openapi(&reg, OpenApiInfo::new("Test", "1.0.0"));
        let components = spec.components.as_ref().unwrap();
        assert!(components.schemas.contains_key("ProblemDetails"));
        assert_eq!(components.security_schemes.len(), 3);
        for scheme in ["bearerAuth", "sessionCookie", "apiKeyAuth"] {
            assert!(components.security_schemes.contains_key(scheme));
        }

        let op = spec.paths["/users/{id}"].get.as_ref().unwrap();
        for status in ["200", "400", "422"] {
            assert!(op.responses.contains_key(status));
        }
        assert!(op.request_body.is_some());
    }

    #[test]
    fn openapi_generated_spec_matches_inline_snapshot() {
        use crate::routing::Matcher;

        let mut reg = RouteRegistry::new();
        reg.register(
            RouteSpec::get("/users/:id")
                .r#as("users.show")
                .where_param("id", Matcher::Uuid)
                .into_route_info(),
        );
        let create_body = OpenApiSchema::object()
            .with_required_property("name", OpenApiSchema::string().with_min_length(1))
            .with_property("age", OpenApiSchema::integer().with_minimum(0));
        reg.register(
            RouteSpec::post("/users")
                .r#as("users.create")
                .with_request_schema(create_body)
                .into_route_info(),
        );

        let spec = generate_openapi(&reg, OpenApiInfo::new("Test API", "1.0.0"));
        insta::assert_json_snapshot!(spec, @r###"
        {
          "openapi": "3.1.0",
          "info": {
            "title": "Test API",
            "version": "1.0.0"
          },
          "paths": {
            "/users": {
              "post": {
                "operationId": "users.create",
                "summary": "users.create",
                "requestBody": {
                  "content": {
                    "application/json": {
                      "schema": {
                        "properties": {
                          "age": {
                            "format": "int64",
                            "minimum": 0,
                            "type": "integer"
                          },
                          "name": {
                            "minLength": 1,
                            "type": "string"
                          }
                        },
                        "required": [
                          "name"
                        ],
                        "type": "object"
                      }
                    }
                  },
                  "description": "Request payload",
                  "required": true
                },
                "responses": {
                  "200": {
                    "description": "Successful response"
                  },
                  "400": {
                    "description": "Bad Request (RFC 9457 Problem Details)"
                  },
                  "422": {
                    "description": "Validation Failed (RFC 9457 Problem Details)"
                  }
                }
              }
            },
            "/users/{id}": {
              "get": {
                "operationId": "users.show",
                "summary": "users.show",
                "parameters": [
                  {
                    "name": "id",
                    "in": "path",
                    "required": true,
                    "schema": {
                      "type": "string",
                      "format": "uuid"
                    }
                  }
                ],
                "responses": {
                  "200": {
                    "description": "Successful response"
                  },
                  "400": {
                    "description": "Bad Request (RFC 9457 Problem Details)"
                  },
                  "422": {
                    "description": "Validation Failed (RFC 9457 Problem Details)"
                  }
                }
              }
            }
          },
          "components": {
            "schemas": {
              "ProblemDetails": {
                "properties": {
                  "code": {
                    "type": "string"
                  },
                  "detail": {
                    "type": "string"
                  },
                  "details": {
                    "items": {
                      "properties": {
                        "field": {
                          "type": "string"
                        },
                        "message": {
                          "type": "string"
                        }
                      },
                      "type": "object"
                    },
                    "type": "array"
                  },
                  "instance": {
                    "format": "uri-reference",
                    "type": "string"
                  },
                  "request_id": {
                    "type": "string"
                  },
                  "status": {
                    "type": "integer"
                  },
                  "title": {
                    "type": "string"
                  },
                  "type": {
                    "format": "uri",
                    "type": "string"
                  }
                },
                "required": [
                  "title",
                  "status",
                  "code"
                ],
                "type": "object"
              }
            },
            "securitySchemes": {
              "apiKeyAuth": {
                "in": "header",
                "name": "X-API-Key",
                "type": "apiKey"
              },
              "bearerAuth": {
                "bearerFormat": "JWT",
                "scheme": "bearer",
                "type": "http"
              },
              "sessionCookie": {
                "in": "cookie",
                "name": "rume_session",
                "type": "apiKey"
              }
            }
          }
        }
        "###);
    }

    #[test]
    fn openapi_schema_builder_matrix_matches_inline_snapshot() {
        let matrix = vec![
            OpenApiSchema::string(),
            OpenApiSchema::integer(),
            OpenApiSchema::number(),
            OpenApiSchema::boolean(),
            OpenApiSchema::object(),
            OpenApiSchema::uuid(),
            OpenApiSchema::array(OpenApiSchema::number()),
            OpenApiSchema::string().with_range(2, 5),
            OpenApiSchema::integer().with_minimum(0).with_maximum(10),
            OpenApiSchema::string()
                .with_pattern("^x")
                .with_format("custom"),
            OpenApiSchema::object()
                .with_required_property("id", OpenApiSchema::uuid())
                .with_property(
                    "tags",
                    OpenApiSchema::array(OpenApiSchema::string().with_min_length(1)),
                ),
        ];

        insta::assert_json_snapshot!(matrix, @r###"
        [
          {
            "type": "string"
          },
          {
            "type": "integer",
            "format": "int64"
          },
          {
            "type": "number"
          },
          {
            "type": "boolean"
          },
          {
            "type": "object"
          },
          {
            "type": "string",
            "format": "uuid"
          },
          {
            "type": "array",
            "items": {
              "type": "number"
            }
          },
          {
            "type": "string",
            "minLength": 2,
            "maxLength": 5
          },
          {
            "type": "integer",
            "format": "int64",
            "minimum": 0,
            "maximum": 10
          },
          {
            "type": "string",
            "format": "custom",
            "pattern": "^x"
          },
          {
            "type": "object",
            "properties": {
              "id": {
                "type": "string",
                "format": "uuid"
              },
              "tags": {
                "type": "array",
                "items": {
                  "type": "string",
                  "minLength": 1
                }
              }
            },
            "required": [
              "id"
            ]
          }
        ]
        "###);
    }
}
