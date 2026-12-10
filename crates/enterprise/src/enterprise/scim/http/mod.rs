//! SCIM 2.0 HTTP routes for Rume (gated behind `scim` feature).

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};

use super::{
    ScimErrorResponse, ScimGroup, ScimListQuery, ScimPatchRequest, ScimStore, ScimStoreError,
    ScimUser,
};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, OriginalUri, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{Route, get};
use rume_security::tenant::Tenant;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use tower::{Layer, Service};

/// Media type required by RFC 7644 for SCIM 2.0 responses.
pub const SCIM_JSON_MEDIA_TYPE: &str = "application/scim+json";

/// Static RFC 7644 error fallback used if serializing a SCIM response fails.
const SCIM_SERIALIZATION_FALLBACK: &str = r#"{"schemas":["urn:ietf:params:scim:api:messages:2.0:Error"],"detail":"failed to serialize SCIM response","status":"500"}"#;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListParams {
    filter: Option<String>,
    start_index: Option<usize>,
    count: Option<usize>,
}

impl From<ListParams> for ScimListQuery {
    fn from(p: ListParams) -> Self {
        Self {
            filter: p.filter,
            start_index: p.start_index.unwrap_or(1),
            count: p.count,
        }
    }
}

fn scim_json<T: Serialize>(
    status: StatusCode,
    value: &T,
    etag: Option<&str>,
    location: Option<&str>,
) -> Response {
    match serde_json::to_vec(value) {
        Ok(bytes) => {
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE);
            if let Some(tag) = etag
                && let Ok(val) = HeaderValue::from_str(tag)
            {
                builder = builder.header(header::ETAG, val);
            }
            if let Some(loc) = location
                && let Ok(val) = HeaderValue::from_str(loc)
            {
                builder = builder.header(header::LOCATION, val);
            }
            builder
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(_) => {
            // Why: return a static JSON 500 fallback directly instead of calling `scim_error`
            // -> `scim_json`, breaking potential infinite recursion on serialization failure (`RC-26`).
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                .body(Body::from(SCIM_SERIALIZATION_FALLBACK))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

fn scim_error(err: ScimStoreError) -> Response {
    let status =
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = err.to_scim_error(&rume_foundation::state::Environment::for_error_rendering());
    scim_json(status, &body, None, None)
}

fn scim_status_error(status: StatusCode, scim_type: Option<&str>, detail: &str) -> Response {
    let body = ScimErrorResponse::new(status.as_u16(), scim_type, Some(detail));
    scim_json(status, &body, None, None)
}

fn validate_scim_content_type(headers: &HeaderMap) -> Option<Response> {
    let Some(raw) = headers.get(header::CONTENT_TYPE) else {
        return Some(scim_status_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            None,
            "missing Content-Type header; expected application/scim+json or application/json",
        ));
    };
    let Ok(ct) = raw.to_str() else {
        return Some(scim_status_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            None,
            "invalid Content-Type header",
        ));
    };
    let essence = ct.split(';').next().unwrap_or("").trim();
    if essence.eq_ignore_ascii_case(SCIM_JSON_MEDIA_TYPE)
        || essence.eq_ignore_ascii_case("application/json")
    {
        None
    } else {
        Some(scim_status_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            None,
            &format!(
                "unsupported Content-Type '{essence}'; expected application/scim+json or application/json"
            ),
        ))
    }
}

/// Folds all `If-Match` request headers into a single RFC 9110 comma-separated string so
/// downstream atomic CAS in [`ScimStore`] sees every header line (`P2-08`).
fn extract_if_match_header(headers: &HeaderMap) -> Result<Option<String>, ScimStoreError> {
    let mut values = Vec::new();
    for raw in headers.get_all(header::IF_MATCH) {
        let Ok(s) = raw.to_str() else {
            return Err(ScimStoreError::PreconditionFailed {
                detail: "invalid If-Match header".into(),
            });
        };
        values.push(s.trim());
    }
    if values.is_empty() {
        Ok(None)
    } else {
        Ok(Some(values.join(", ")))
    }
}

/// Percent-encodes a single URI path segment per RFC 3986 (leaving only unreserved bytes
/// `ALPHA / DIGIT / "-" / "." / "_" / "~"` unencoded).
fn percent_encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Builds the RFC 7644 `Location` header for a newly created resource, preserving any
/// mount prefix and scheme/authority present on `original_uri` and percent-encoding `id`.
fn build_created_location(original_uri: &Uri, id: &str) -> String {
    let base_path = original_uri.path().trim_end_matches('/');
    let encoded_id = percent_encode_path_segment(id);
    if let (Some(scheme), Some(authority)) = (original_uri.scheme_str(), original_uri.authority()) {
        format!("{scheme}://{authority}{base_path}/{encoded_id}")
    } else {
        format!("{base_path}/{encoded_id}")
    }
}

/// Verifies a presented SCIM bearer token and resolves the tenant it is bound to.
///
/// Implementations must perform constant-time token comparison and must never return a
/// tenant for an unknown token.
pub trait ScimTokenVerifier: Send + Sync {
    /// Returns the verified tenant for `presented_token`, or `None` when it is invalid.
    fn verify(&self, presented_token: &str) -> Option<Tenant>;
}

#[derive(Clone)]
struct TokenEntry {
    token: SecretString,
    tenant: Tenant,
}

/// Default rotatable, tenant-bound [`ScimTokenVerifier`].
///
/// Multiple tokens may be active at once (for rotation) and each token maps to exactly one
/// tenant. Tokens are compared in constant time and never exposed through `Debug`.
#[derive(Clone, Default)]
pub struct ScimTokenRegistry {
    entries: Arc<RwLock<Vec<TokenEntry>>>,
}

impl std::fmt::Debug for ScimTokenRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .entries
            .read()
            .map(|entries| entries.len())
            .unwrap_or(0);
        f.debug_struct("ScimTokenRegistry")
            .field("tokens", &format!("[{count} REDACTED]"))
            .finish()
    }
}

impl ScimTokenRegistry {
    /// Creates an empty token registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds (or rotates in) a token bound to `tenant`. An empty token is ignored.
    pub fn insert(&self, token: impl Into<String>, tenant: Tenant) {
        let token = token.into();
        if token.trim().is_empty() {
            return;
        }
        if let Ok(mut entries) = self.entries.write() {
            entries.retain(|entry| {
                !bool::from(
                    token
                        .as_bytes()
                        .ct_eq(entry.token.expose_secret().as_bytes()),
                )
            });
            entries.push(TokenEntry {
                token: SecretString::from(token),
                tenant,
            });
        }
    }

    /// Removes a token (rotation out). Returns whether a matching token was present.
    pub fn remove(&self, token: &str) -> bool {
        let Ok(mut entries) = self.entries.write() else {
            return false;
        };
        let before = entries.len();
        entries.retain(|entry| {
            !bool::from(
                token
                    .as_bytes()
                    .ct_eq(entry.token.expose_secret().as_bytes()),
            )
        });
        entries.len() != before
    }
}

impl ScimTokenVerifier for ScimTokenRegistry {
    fn verify(&self, presented_token: &str) -> Option<Tenant> {
        let entries = self.entries.read().ok()?;
        let mut verified = None;
        // Scan every entry without early return so timing does not reveal which token matched.
        for entry in entries.iter() {
            if bool::from(
                presented_token
                    .as_bytes()
                    .ct_eq(entry.token.expose_secret().as_bytes()),
            ) {
                verified = Some(entry.tenant.clone());
            }
        }
        verified
    }
}

/// Bearer-token authentication [`Layer`] for [`scim_routes`].
///
/// On success it attaches the verified [`Tenant`] to the request extensions, which the
/// SCIM handlers require. Credentials are validated in constant time and missing or invalid
/// credentials produce an RFC 7644 `401 Unauthorized` response.
#[derive(Clone)]
pub struct ScimBearerAuthLayer {
    verifier: Arc<dyn ScimTokenVerifier>,
}

impl std::fmt::Debug for ScimBearerAuthLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScimBearerAuthLayer")
            .field("verifier", &"[REDACTED]")
            .finish()
    }
}

impl ScimBearerAuthLayer {
    /// Creates a single-tenant auth layer requiring `Authorization: Bearer <token>`.
    ///
    /// The default tenant identifier is `"default"`; use [`Self::with_tenant`] when the
    /// deployment needs a different tenant scope.
    ///
    /// # Panics
    ///
    /// Panics if `token` is empty or whitespace-only.
    pub fn new(token: impl Into<String>) -> Self {
        Self::with_tenant(token, "default")
    }

    /// Creates a single-tenant auth layer bound to an explicit tenant identifier.
    ///
    /// # Panics
    ///
    /// Panics if `token` is empty or whitespace-only.
    pub fn with_tenant(token: impl Into<String>, tenant_id: impl Into<String>) -> Self {
        let token = token.into();
        assert!(
            !token.trim().is_empty(),
            "ScimBearerAuthLayer token must be non-empty"
        );
        let registry = ScimTokenRegistry::new();
        let tenant_id = tenant_id.into();
        registry.insert(token, Tenant::new(tenant_id.clone(), tenant_id));
        Self::from_verifier(Arc::new(registry))
    }

    /// Creates an auth layer backed by any [`ScimTokenVerifier`].
    pub fn from_verifier(verifier: Arc<dyn ScimTokenVerifier>) -> Self {
        Self { verifier }
    }
}

impl<S> Layer<S> for ScimBearerAuthLayer {
    type Service = ScimBearerAuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ScimBearerAuthService {
            inner,
            verifier: Arc::clone(&self.verifier),
        }
    }
}

/// Tower [`Service`] produced by [`ScimBearerAuthLayer`].
#[derive(Clone)]
pub struct ScimBearerAuthService<S> {
    inner: S,
    verifier: Arc<dyn ScimTokenVerifier>,
}

impl<S> Service<Request<Body>> for ScimBearerAuthService<S>
where
    S: Service<Request<Body>, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let mut auth_headers = req.headers().get_all(header::AUTHORIZATION).iter();
        let presented = match (auth_headers.next(), auth_headers.next()) {
            (Some(val), None) => val
                .to_str()
                .ok()
                .and_then(|s| s.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token.trim())
                .filter(|token| !token.is_empty()),
            _ => None,
        };
        let tenant = presented.and_then(|token| self.verifier.verify(token));

        let Some(tenant) = tenant else {
            let mut res = scim_status_error(
                StatusCode::UNAUTHORIZED,
                None,
                "missing or invalid SCIM bearer token",
            );
            res.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"scim\""),
            );
            return Box::pin(async move { Ok(res) });
        };

        req.extensions_mut().insert(tenant);
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move { inner.call(req).await })
    }
}

fn parse_scim_body<T: serde::de::DeserializeOwned>(bytes: &Bytes) -> Result<T, ScimStoreError> {
    serde_json::from_slice(bytes).map_err(|err| ScimStoreError::BadRequest {
        scim_type: Some("invalidSyntax"),
        detail: err.to_string(),
    })
}

async fn list_users<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Query(params): Query<ListParams>,
) -> Response {
    let query: ScimListQuery = params.into();
    if let Err(err) = query.validate() {
        return scim_error(err);
    }
    match store.list_users(tenant.id.as_str(), query).await {
        Ok(list) => scim_json(StatusCode::OK, &list, None, None),
        Err(err) => scim_error(err),
    }
}

async fn create_user<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    OriginalUri(original_uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = validate_scim_content_type(&headers) {
        return res;
    }
    let user: ScimUser = match parse_scim_body(&body) {
        Ok(u) => u,
        Err(err) => return scim_error(err),
    };
    match store.create_user(tenant.id.as_str(), user).await {
        Ok(created) => {
            let etag = created.meta.as_ref().and_then(|m| m.version.as_deref());
            let location = build_created_location(&original_uri, &created.id);
            scim_json(StatusCode::CREATED, &created, etag, Some(&location))
        }
        Err(err) => scim_error(err),
    }
}

async fn get_user<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    match store.get_user(tenant.id.as_str(), &id).await {
        Ok(user) => {
            let etag = user.meta.as_ref().and_then(|m| m.version.as_deref());
            scim_json(StatusCode::OK, &user, etag, None)
        }
        Err(err) => scim_error(err),
    }
}

async fn replace_user<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = validate_scim_content_type(&headers) {
        return res;
    }
    let expected_version = match extract_if_match_header(&headers) {
        Ok(v) => v,
        Err(err) => return scim_error(err),
    };
    let user: ScimUser = match parse_scim_body(&body) {
        Ok(u) => u,
        Err(err) => return scim_error(err),
    };
    match store
        .replace_user(tenant.id.as_str(), &id, user, expected_version.as_deref())
        .await
    {
        Ok(updated) => {
            let etag = updated.meta.as_ref().and_then(|m| m.version.as_deref());
            scim_json(StatusCode::OK, &updated, etag, None)
        }
        Err(err) => scim_error(err),
    }
}

async fn patch_user<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = validate_scim_content_type(&headers) {
        return res;
    }
    let expected_version = match extract_if_match_header(&headers) {
        Ok(v) => v,
        Err(err) => return scim_error(err),
    };
    let patch: ScimPatchRequest = match parse_scim_body(&body) {
        Ok(p) => p,
        Err(err) => return scim_error(err),
    };
    if let Err(err) = patch.validate() {
        return scim_error(err);
    }
    match store
        .patch_user(tenant.id.as_str(), &id, patch, expected_version.as_deref())
        .await
    {
        Ok(updated) => {
            let etag = updated.meta.as_ref().and_then(|m| m.version.as_deref());
            scim_json(StatusCode::OK, &updated, etag, None)
        }
        Err(err) => scim_error(err),
    }
}

async fn delete_user<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let expected_version = match extract_if_match_header(&headers) {
        Ok(v) => v,
        Err(err) => return scim_error(err),
    };
    match store
        .delete_user(tenant.id.as_str(), &id, expected_version.as_deref())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => scim_error(err),
    }
}

async fn list_groups<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Query(params): Query<ListParams>,
) -> Response {
    let query: ScimListQuery = params.into();
    if let Err(err) = query.validate() {
        return scim_error(err);
    }
    match store.list_groups(tenant.id.as_str(), query).await {
        Ok(list) => scim_json(StatusCode::OK, &list, None, None),
        Err(err) => scim_error(err),
    }
}

async fn create_group<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    OriginalUri(original_uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = validate_scim_content_type(&headers) {
        return res;
    }
    let group: ScimGroup = match parse_scim_body(&body) {
        Ok(g) => g,
        Err(err) => return scim_error(err),
    };
    match store.create_group(tenant.id.as_str(), group).await {
        Ok(created) => {
            let etag = created.meta.as_ref().and_then(|m| m.version.as_deref());
            let location = build_created_location(&original_uri, &created.id);
            scim_json(StatusCode::CREATED, &created, etag, Some(&location))
        }
        Err(err) => scim_error(err),
    }
}

async fn get_group<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    match store.get_group(tenant.id.as_str(), &id).await {
        Ok(group) => {
            let etag = group.meta.as_ref().and_then(|m| m.version.as_deref());
            scim_json(StatusCode::OK, &group, etag, None)
        }
        Err(err) => scim_error(err),
    }
}

async fn replace_group<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = validate_scim_content_type(&headers) {
        return res;
    }
    let expected_version = match extract_if_match_header(&headers) {
        Ok(v) => v,
        Err(err) => return scim_error(err),
    };
    let group: ScimGroup = match parse_scim_body(&body) {
        Ok(g) => g,
        Err(err) => return scim_error(err),
    };
    match store
        .replace_group(tenant.id.as_str(), &id, group, expected_version.as_deref())
        .await
    {
        Ok(updated) => {
            let etag = updated.meta.as_ref().and_then(|m| m.version.as_deref());
            scim_json(StatusCode::OK, &updated, etag, None)
        }
        Err(err) => scim_error(err),
    }
}

async fn patch_group<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(res) = validate_scim_content_type(&headers) {
        return res;
    }
    let expected_version = match extract_if_match_header(&headers) {
        Ok(v) => v,
        Err(err) => return scim_error(err),
    };
    let patch: ScimPatchRequest = match parse_scim_body(&body) {
        Ok(p) => p,
        Err(err) => return scim_error(err),
    };
    if let Err(err) = patch.validate() {
        return scim_error(err);
    }
    match store
        .patch_group(tenant.id.as_str(), &id, patch, expected_version.as_deref())
        .await
    {
        Ok(updated) => {
            let etag = updated.meta.as_ref().and_then(|m| m.version.as_deref());
            scim_json(StatusCode::OK, &updated, etag, None)
        }
        Err(err) => scim_error(err),
    }
}

async fn delete_group<S: ScimStore>(
    State(store): State<S>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let expected_version = match extract_if_match_header(&headers) {
        Ok(v) => v,
        Err(err) => return scim_error(err),
    };
    match store
        .delete_group(tenant.id.as_str(), &id, expected_version.as_deref())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => scim_error(err),
    }
}

/// Builds an Axum [`Router`] exposing RFC 7644 `/scim/v2/Users` and `/scim/v2/Groups` CRUD routes,
/// protected by the required `auth_layer` middleware (e.g. [`ScimBearerAuthLayer`]).
pub fn scim_routes<S, L>(store: S, auth_layer: L) -> Router
where
    S: ScimStore + Clone + Send + Sync + 'static,
    L: Layer<Route> + Clone + Send + Sync + 'static,
    L::Service: Service<Request<Body>> + Clone + Send + Sync + 'static,
    <L::Service as Service<Request<Body>>>::Response: IntoResponse + 'static,
    <L::Service as Service<Request<Body>>>::Error: Into<Infallible> + 'static,
    <L::Service as Service<Request<Body>>>::Future: Send + 'static,
{
    Router::new()
        .route(
            "/scim/v2/Users",
            get(list_users::<S>).post(create_user::<S>),
        )
        .route(
            "/scim/v2/Users/{id}",
            get(get_user::<S>)
                .put(replace_user::<S>)
                .patch(patch_user::<S>)
                .delete(delete_user::<S>),
        )
        .route(
            "/scim/v2/Groups",
            get(list_groups::<S>).post(create_group::<S>),
        )
        .route(
            "/scim/v2/Groups/{id}",
            get(get_group::<S>)
                .put(replace_group::<S>)
                .patch(patch_group::<S>)
                .delete(delete_group::<S>),
        )
        .layer(auth_layer)
        .with_state(store)
}

#[cfg(test)]
mod tests {
    use crate::enterprise::scim::{
        InMemoryScimStore, SCIM_GROUP_SCHEMA, SCIM_USER_SCHEMA, ScimGroup, ScimListResponse,
        ScimUser,
    };
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    use super::*;

    const TEST_TOKEN: &str = "test-scim-secret";
    const TEST_AUTH: &str = "Bearer test-scim-secret";

    #[tokio::test]
    async fn scim_http_users_and_groups_crud_and_filter_roundtrip() {
        let store = InMemoryScimStore::new();
        let app = scim_routes(store, ScimBearerAuthLayer::new(TEST_TOKEN));

        // 1. Create User
        let user_payload = ScimUser::new("", "alice").with_email("alice@example.com", true);
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scim/v2/Users")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .body(Body::from(serde_json::to_vec(&user_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some(SCIM_JSON_MEDIA_TYPE)
        );
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let created_user: ScimUser = serde_json::from_slice(&body).unwrap();
        assert!(!created_user.id.is_empty());
        assert_eq!(created_user.user_name, "alice");
        assert!(created_user.schemas.contains(&SCIM_USER_SCHEMA.to_string()));

        // 2. List Users with filter + pagination
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/scim/v2/Users?filter=userName%20eq%20%22alice%22&startIndex=1&count=10")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let list: ScimListResponse<ScimUser> = serde_json::from_slice(&body).unwrap();
        assert_eq!(list.total_results, 1);
        assert_eq!(list.start_index, 1);
        assert_eq!(list.resources[0].id, created_user.id);

        // 3. Patch User
        let patch_body = serde_json::json!({
            "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
            "Operations": [
                { "op": "replace", "path": "active", "value": false }
            ]
        });
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/scim/v2/Users/{}", created_user.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .body(Body::from(serde_json::to_vec(&patch_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let patched_user: ScimUser = serde_json::from_slice(&body).unwrap();
        assert!(!patched_user.active);

        // 4. Replace User (PUT)
        let mut replacement = patched_user.clone();
        replacement.display_name = Some("Alice Replaced".to_string());
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/scim/v2/Users/{}", created_user.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .body(Body::from(serde_json::to_vec(&replacement).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let replaced_user: ScimUser = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            replaced_user.display_name.as_deref(),
            Some("Alice Replaced")
        );

        // 5. Delete User -> 204, then GET -> 404
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/scim/v2/Users/{}", created_user.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/scim/v2/Users/{}", created_user.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // 6. Group CRUD roundtrip
        let group_payload = ScimGroup::new("", "Engineering");
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scim/v2/Groups")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .body(Body::from(serde_json::to_vec(&group_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let created_group: ScimGroup = serde_json::from_slice(&body).unwrap();
        assert!(!created_group.id.is_empty());
        assert!(
            created_group
                .schemas
                .contains(&SCIM_GROUP_SCHEMA.to_string())
        );

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/scim/v2/Groups?filter=displayName%20eq%20%22Engineering%22&startIndex=1&count=10")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let group_list: ScimListResponse<ScimGroup> = serde_json::from_slice(&body).unwrap();
        assert_eq!(group_list.total_results, 1);

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/scim/v2/Groups/{}", created_group.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);

        let res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/scim/v2/Groups/{}", created_group.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn scim_http_enforces_content_type_location_and_if_match() {
        let store = InMemoryScimStore::new();
        let app = scim_routes(store, ScimBearerAuthLayer::new(TEST_TOKEN));

        // 1. Invalid Content-Type -> 415 Unsupported Media Type
        let user_payload = ScimUser::new("", "bob");
        let res_bad_ct = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scim/v2/Users")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from(serde_json::to_vec(&user_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_bad_ct.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // 2. Valid Content-Type with charset parameter -> 201 Created + Location header
        let res_created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scim/v2/Users")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                    .body(Body::from(serde_json::to_vec(&user_payload).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_created.status(), StatusCode::CREATED);
        let location = res_created
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let etag = res_created
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_string();
        let body = to_bytes(res_created.into_body(), usize::MAX).await.unwrap();
        let created: ScimUser = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            location.as_deref(),
            Some(format!("/scim/v2/Users/{}", created.id).as_str())
        );

        // 3. Stale If-Match on PATCH -> 412 Precondition Failed
        let patch_body = serde_json::json!({
            "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
            "Operations": [{ "op": "replace", "path": "active", "value": false }]
        });
        let res_stale = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/scim/v2/Users/{}", created.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .header(header::IF_MATCH, "W/\"v0\"")
                    .body(Body::from(serde_json::to_vec(&patch_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_stale.status(), StatusCode::PRECONDITION_FAILED);

        // 4. Matching If-Match on DELETE -> 204 No Content
        let res_del = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/scim/v2/Users/{}", created.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::IF_MATCH, etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_del.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn scim_p2_08_auth_multi_header_if_match_concurrent_cas_and_percent_encoded_location() {
        let store = InMemoryScimStore::new();
        let app = scim_routes(store.clone(), ScimBearerAuthLayer::new(TEST_TOKEN));

        // 1. Auth enforcement: missing or wrong bearer token -> 401 Unauthorized.
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/scim/v2/Users")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert!(unauth.headers().contains_key(header::WWW_AUTHENTICATE));

        let wrong_tok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/scim/v2/Users")
                    .header(header::AUTHORIZATION, "Bearer wrong-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_tok.status(), StatusCode::UNAUTHORIZED);

        // 2. Percent-encoded Location + preserved mount prefix under `.nest("/tenant/acme", ...)`.
        let nested = Router::new().nest(
            "/tenant/acme",
            scim_routes(store.clone(), ScimBearerAuthLayer::new(TEST_TOKEN)),
        );
        let special_user = ScimUser::new("", "charlie");
        let res_created = nested
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/tenant/acme/scim/v2/Users")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .body(Body::from(serde_json::to_vec(&special_user).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_created.status(), StatusCode::CREATED);
        let special_location = res_created
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let created_special: ScimUser =
            serde_json::from_slice(&to_bytes(res_created.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(
            special_location.as_deref(),
            Some(format!("/tenant/acme/scim/v2/Users/{}", created_special.id).as_str())
        );
        // Percent-encoding of identifiers is still exercised directly.
        assert_eq!(
            build_created_location(
                &"/tenant/acme/scim/v2/Users".parse::<Uri>().unwrap(),
                "user/a b?c#d"
            ),
            "/tenant/acme/scim/v2/Users/user%2Fa%20b%3Fc%23d"
        );

        // 3. Multi-header `If-Match` folding: second header line carries the matching ETag.
        let dave = ScimUser::new("", "dave");
        let res_dave = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/scim/v2/Users")
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .body(Body::from(serde_json::to_vec(&dave).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let etag_v1 = res_dave
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let created_dave: ScimUser =
            serde_json::from_slice(&to_bytes(res_dave.into_body(), usize::MAX).await.unwrap())
                .unwrap();

        let patch_body = serde_json::json!({
            "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
            "Operations": [{ "op": "replace", "path": "active", "value": false }]
        });
        let res_multi_if_match = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/scim/v2/Users/{}", created_dave.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .header(header::IF_MATCH, "\"other,with,comma\"")
                    .header(header::IF_MATCH, etag_v1.as_str())
                    .body(Body::from(serde_json::to_vec(&patch_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_multi_if_match.status(), StatusCode::OK);

        // 4. Stale `etag_v1` now fails atomically with 412 Precondition Failed.
        let mut repl = created_dave.clone();
        repl.display_name = Some("Stale Update".to_string());
        let res_conflict = app
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/scim/v2/Users/{}", created_dave.id))
                    .header(header::AUTHORIZATION, TEST_AUTH)
                    .header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE)
                    .header(header::IF_MATCH, etag_v1)
                    .body(Body::from(serde_json::to_vec(&repl).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_conflict.status(), StatusCode::PRECONDITION_FAILED);

        // 5. Absolute URI with scheme + authority is preserved in Location.
        let abs_uri: Uri = "https://api.example.com/scim/v2/Users".parse().unwrap();
        assert_eq!(
            build_created_location(&abs_uri, "id with space"),
            "https://api.example.com/scim/v2/Users/id%20with%20space"
        );
    }

    fn version_number(etag: &str) -> u64 {
        etag.trim()
            .trim_start_matches("W/\"v")
            .trim_end_matches('"')
            .parse()
            .expect("version etag must be W/\"v<n>\"")
    }

    async fn request(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        if_match: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(tag) = if_match {
            builder = builder.header(header::IF_MATCH, tag);
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, SCIM_JSON_MEDIA_TYPE);
                Body::from(serde_json::to_vec(&value).unwrap())
            }
            None => Body::empty(),
        };
        app.clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap()
    }

    fn two_tenant_app() -> Router {
        let registry = ScimTokenRegistry::new();
        registry.insert("token-a", Tenant::new("tenant-a", "tenant-a"));
        registry.insert("token-b", Tenant::new("tenant-b", "tenant-b"));
        scim_routes(
            InMemoryScimStore::new(),
            ScimBearerAuthLayer::from_verifier(Arc::new(registry)),
        )
    }

    #[tokio::test]
    async fn cross_tenant_get_put_patch_delete_return_404() {
        let app = two_tenant_app();
        let created = request(
            &app,
            "POST",
            "/scim/v2/Users",
            "token-a",
            None,
            Some(serde_json::to_value(ScimUser::new("", "alice")).unwrap()),
        )
        .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let user: ScimUser =
            serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let uri = format!("/scim/v2/Users/{}", user.id);

        let get = request(&app, "GET", &uri, "token-b", None, None).await;
        assert_eq!(get.status(), StatusCode::NOT_FOUND);

        let put = request(
            &app,
            "PUT",
            &uri,
            "token-b",
            None,
            Some(serde_json::to_value(ScimUser::new("", "alice")).unwrap()),
        )
        .await;
        assert_eq!(put.status(), StatusCode::NOT_FOUND);

        let patch = request(
            &app,
            "PATCH",
            &uri,
            "token-b",
            None,
            Some(serde_json::json!({
                "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                "Operations": [{ "op": "replace", "path": "active", "value": false }]
            })),
        )
        .await;
        assert_eq!(patch.status(), StatusCode::NOT_FOUND);

        let delete = request(&app, "DELETE", &uri, "token-b", None, None).await;
        assert_eq!(delete.status(), StatusCode::NOT_FOUND);

        // The owning tenant still sees the untouched resource.
        let owner_get = request(&app, "GET", &uri, "token-a", None, None).await;
        assert_eq!(owner_get.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn post_ignores_client_supplied_id_and_meta() {
        let app = scim_routes(
            InMemoryScimStore::new(),
            ScimBearerAuthLayer::new(TEST_TOKEN),
        );
        let mut payload = ScimUser::new("client-id", "zoe");
        payload.meta = Some(crate::enterprise::scim::ScimMeta {
            resource_type: "Hacker".into(),
            created: Some("1970-01-01T00:00:00Z".into()),
            last_modified: Some("1970-01-01T00:00:00Z".into()),
            location: Some("/evil".into()),
            version: Some("W/\"v999999\"".into()),
        });
        let res = request(
            &app,
            "POST",
            "/scim/v2/Users",
            TEST_TOKEN,
            None,
            Some(serde_json::to_value(payload).unwrap()),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let created: ScimUser =
            serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_ne!(created.id, "client-id");
        let meta = created.meta.as_ref().unwrap();
        assert_eq!(meta.resource_type, "User");
        assert_ne!(meta.created.as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_ne!(meta.location.as_deref(), Some("/evil"));
        assert_ne!(meta.version.as_deref(), Some("W/\"v999999\""));
        assert!(
            meta.version
                .as_deref()
                .is_some_and(|v| v.starts_with("W/\"v"))
        );

        let mut group_payload = ScimGroup::new("client-group-id", "Ops");
        group_payload.meta = Some(crate::enterprise::scim::ScimMeta {
            resource_type: "Hacker".into(),
            version: Some("W/\"v999999\"".into()),
            ..crate::enterprise::scim::ScimMeta::default()
        });
        let res = request(
            &app,
            "POST",
            "/scim/v2/Groups",
            TEST_TOKEN,
            None,
            Some(serde_json::to_value(group_payload).unwrap()),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let created_group: ScimGroup =
            serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_ne!(created_group.id, "client-group-id");
        let group_meta = created_group.meta.as_ref().unwrap();
        assert_eq!(group_meta.resource_type, "Group");
        assert_ne!(group_meta.version.as_deref(), Some("W/\"v999999\""));
    }

    #[tokio::test]
    async fn delete_and_recreate_yields_strictly_greater_etag_and_stale_if_match_is_412() {
        let app = scim_routes(
            InMemoryScimStore::new(),
            ScimBearerAuthLayer::new(TEST_TOKEN),
        );
        let first = request(
            &app,
            "POST",
            "/scim/v2/Users",
            TEST_TOKEN,
            None,
            Some(serde_json::to_value(ScimUser::new("", "erin")).unwrap()),
        )
        .await;
        assert_eq!(first.status(), StatusCode::CREATED);
        let first_etag = first
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let first_user: ScimUser =
            serde_json::from_slice(&to_bytes(first.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let uri = format!("/scim/v2/Users/{}", first_user.id);
        let deleted = request(&app, "DELETE", &uri, TEST_TOKEN, Some(&first_etag), None).await;
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

        let second = request(
            &app,
            "POST",
            "/scim/v2/Users",
            TEST_TOKEN,
            None,
            Some(serde_json::to_value(ScimUser::new("", "erin")).unwrap()),
        )
        .await;
        assert_eq!(second.status(), StatusCode::CREATED);
        let second_etag = second
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let second_user: ScimUser =
            serde_json::from_slice(&to_bytes(second.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert!(version_number(&second_etag) > version_number(&first_etag));

        let stale_patch = request(
            &app,
            "PATCH",
            &format!("/scim/v2/Users/{}", second_user.id),
            TEST_TOKEN,
            Some(&first_etag),
            Some(serde_json::json!({
                "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                "Operations": [{ "op": "replace", "path": "active", "value": false }]
            })),
        )
        .await;
        assert_eq!(stale_patch.status(), StatusCode::PRECONDITION_FAILED);
    }

    #[tokio::test]
    async fn oversized_count_and_patch_operations_are_rejected_with_400() {
        let app = scim_routes(
            InMemoryScimStore::new(),
            ScimBearerAuthLayer::new(TEST_TOKEN),
        );

        let oversized_count = request(
            &app,
            "GET",
            "/scim/v2/Users?count=201",
            TEST_TOKEN,
            None,
            None,
        )
        .await;
        assert_eq!(oversized_count.status(), StatusCode::BAD_REQUEST);

        let created = request(
            &app,
            "POST",
            "/scim/v2/Users",
            TEST_TOKEN,
            None,
            Some(serde_json::to_value(ScimUser::new("", "frank")).unwrap()),
        )
        .await;
        let user: ScimUser =
            serde_json::from_slice(&to_bytes(created.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let operations: Vec<serde_json::Value> = (0..=100)
            .map(|_| serde_json::json!({ "op": "replace", "path": "active", "value": true }))
            .collect();
        let oversized_patch = request(
            &app,
            "PATCH",
            &format!("/scim/v2/Users/{}", user.id),
            TEST_TOKEN,
            None,
            Some(serde_json::json!({
                "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
                "Operations": operations
            })),
        )
        .await;
        assert_eq!(oversized_patch.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn scim_json_handles_invalid_etag_and_serialization_failure_without_recursion() {
        struct FailSerialize;
        impl Serialize for FailSerialize {
            fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("boom"))
            }
        }

        let res_fail = scim_json(StatusCode::OK, &FailSerialize, None, None);
        assert_eq!(res_fail.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let res_bad_etag = scim_json(
            StatusCode::OK,
            &serde_json::json!({"ok": true}),
            Some("bad\r\netag"),
            None,
        );
        assert_eq!(res_bad_etag.status(), StatusCode::OK);
        assert!(res_bad_etag.headers().get(header::ETAG).is_none());
    }
}

#[cfg(test)]
mod environment_redaction_tests {
    use super::*;

    #[tokio::test]
    async fn internal_errors_are_redacted_outside_development() {
        let response = rume_foundation::state::Environment::new("production")
            .scope(async { scim_error(ScimStoreError::Internal("db password leaked".into())) })
            .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains("db password leaked"), "{text}");
        assert!(text.contains("unexpected error"), "{text}");
    }

    #[tokio::test]
    async fn internal_errors_keep_detail_in_development() {
        let response = rume_foundation::state::Environment::new("development")
            .scope(async { scim_error(ScimStoreError::Internal("db password leaked".into())) })
            .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("db password leaked"));
    }
}
