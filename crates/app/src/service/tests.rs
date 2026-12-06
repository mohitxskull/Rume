use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rume_foundation::AppError;
use rume_http::client::RetryConfig;
use rume_http::client::service::{
    ServiceCallContext, ServiceClientConfig, ServiceClientError, ServiceHttpClient,
    TenantRequirement,
};
use rume_observability::TraceContext;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::{InProcess, ServiceError, ServiceFuture, ServiceRegistry};
use crate::app::{BuildError, Rume};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Order {
    id: u64,
    item: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct OrderId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum FailureMode {
    NotFound,
    Forbidden,
    Conflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorKind {
    NotFound,
    Forbidden,
    Conflict,
}

fn error_kind(err: &AppError) -> ErrorKind {
    match err {
        AppError::NotFound | AppError::NotFoundWithDetail { .. } => ErrorKind::NotFound,
        AppError::Forbidden => ErrorKind::Forbidden,
        AppError::Conflict { .. } => ErrorKind::Conflict,
        other => panic!("unexpected error variant: {other:?}"),
    }
}

/// The same object-safe contract is used by every transport.
trait OrdersApi: Send + Sync + 'static {
    fn get_order(&self, id: OrderId) -> ServiceFuture<'_, Result<Order, AppError>>;
    fn place_order(&self, item: String) -> ServiceFuture<'_, Result<Order, AppError>>;
    fn fail(&self, mode: FailureMode) -> ServiceFuture<'_, Result<Order, AppError>>;
}

struct InProcessOrders {
    next_id: AtomicU64,
}

impl InProcessOrders {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
        }
    }
}

impl OrdersApi for InProcessOrders {
    fn get_order(&self, id: OrderId) -> ServiceFuture<'_, Result<Order, AppError>> {
        Box::pin(async move {
            Ok(Order {
                id: id.0,
                item: "existing".to_string(),
            })
        })
    }

    fn place_order(&self, item: String) -> ServiceFuture<'_, Result<Order, AppError>> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(Order { id, item }) })
    }

    fn fail(&self, mode: FailureMode) -> ServiceFuture<'_, Result<Order, AppError>> {
        Box::pin(async move {
            Err(match mode {
                FailureMode::NotFound => AppError::NotFound,
                FailureMode::Forbidden => AppError::Forbidden,
                FailureMode::Conflict => AppError::conflict("duplicate order"),
            })
        })
    }
}

struct HttpOrders {
    client: ServiceHttpClient,
    context: ServiceCallContext,
}

impl OrdersApi for HttpOrders {
    fn get_order(&self, id: OrderId) -> ServiceFuture<'_, Result<Order, AppError>> {
        Box::pin(async move {
            self.client
                .get(&format!("/v1/orders/{}", id.0), &self.context)
                .await
                .map_err(AppError::from)
        })
    }

    fn place_order(&self, item: String) -> ServiceFuture<'_, Result<Order, AppError>> {
        Box::pin(async move {
            self.client
                .post(
                    "/v1/orders",
                    &self.context,
                    &serde_json::json!({ "item": item }),
                )
                .await
                .map_err(AppError::from)
        })
    }

    fn fail(&self, mode: FailureMode) -> ServiceFuture<'_, Result<Order, AppError>> {
        Box::pin(async move {
            let mode = match mode {
                FailureMode::NotFound => "not-found",
                FailureMode::Forbidden => "forbidden",
                FailureMode::Conflict => "conflict",
            };
            self.client
                .get(&format!("/v1/orders/fail/{mode}"), &self.context)
                .await
                .map_err(AppError::from)
        })
    }
}

#[derive(Deserialize)]
struct PlaceOrder {
    item: String,
}

#[derive(Clone, Default)]
struct PeerState {
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Option<HeaderMap>>>,
}

fn tenant(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-tenant-id")
        .and_then(|value| value.to_str().ok())
}

async fn place_order(
    State(state): State<PeerState>,
    headers: HeaderMap,
    Json(body): Json<PlaceOrder>,
) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    *state.captured.lock().expect("capture headers") = Some(headers.clone());
    if tenant(&headers) != Some("acme") {
        return AppError::Forbidden.into_response();
    }
    Json(Order {
        id: 42,
        item: body.item,
    })
    .into_response()
}

async fn get_order(
    State(state): State<PeerState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    if tenant(&headers) != Some("acme") {
        return AppError::Forbidden.into_response();
    }
    Json(Order {
        id,
        item: "existing".to_string(),
    })
    .into_response()
}

async fn fail_order(headers: HeaderMap, Path(mode): Path<String>) -> Response {
    if tenant(&headers) != Some("acme") {
        return AppError::Forbidden.into_response();
    }
    match mode.as_str() {
        "not-found" => AppError::NotFound.into_response(),
        "forbidden" => AppError::Forbidden.into_response(),
        "conflict" => AppError::conflict("duplicate order").into_response(),
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

struct TestPeer {
    base_url: String,
    state: PeerState,
    shutdown: oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestPeer {
    async fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind peer");
        let addr = listener.local_addr().expect("peer address");
        let state = PeerState::default();
        let app = Router::new()
            .route("/v1/orders", post(place_order))
            .route("/v1/orders/{id}", get(get_order))
            .route("/v1/orders/fail/{mode}", get(fail_order))
            .with_state(state.clone());

        let (shutdown, rx) = oneshot::channel();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
                .expect("serve peer");
        });

        Self {
            base_url: format!("http://{addr}"),
            state,
            shutdown,
            handle,
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown.send(());
        self.handle.await.expect("peer task");
    }
}

fn build_err<T>(result: Result<T, BuildError>) -> BuildError {
    match result {
        Ok(_) => panic!("expected application build to fail"),
        Err(err) => err,
    }
}

fn service_err<T>(result: Result<T, ServiceError>) -> ServiceError {
    match result {
        Ok(_) => panic!("expected service error"),
        Err(err) => err,
    }
}

fn contract_client_config(base_url: &str) -> ServiceClientConfig {
    ServiceClientConfig::try_new(base_url, "orders-contract")
        .expect("valid service client config")
        // The test peer listens on loopback, which the SSRF guard blocks by default.
        .with_private_networks()
        .with_expected_tenant("acme")
        .expect("valid tenant")
        .with_tenant_requirement(TenantRequirement::Required)
        .with_timeout(Duration::from_secs(5))
        .expect("valid timeout")
        .with_connect_timeout(Duration::from_secs(2))
        .expect("valid connect timeout")
        .with_retry(RetryConfig {
            max_attempts: 1,
            ..RetryConfig::default()
        })
        .expect("valid retry policy")
}

async fn run_contract_suite(api: &dyn OrdersApi) {
    let order = api.get_order(OrderId(7)).await.expect("get order");
    assert_eq!(
        order,
        Order {
            id: 7,
            item: "existing".to_string()
        }
    );

    let placed = api
        .place_order("widget".to_string())
        .await
        .expect("place order");
    assert_eq!(placed.item, "widget");
    assert!(placed.id > 0);

    let err = api
        .fail(FailureMode::NotFound)
        .await
        .expect_err("not found");
    assert_eq!(error_kind(&err), ErrorKind::NotFound);

    let err = api
        .fail(FailureMode::Forbidden)
        .await
        .expect_err("forbidden");
    assert_eq!(error_kind(&err), ErrorKind::Forbidden);

    let err = api.fail(FailureMode::Conflict).await.expect_err("conflict");
    assert_eq!(error_kind(&err), ErrorKind::Conflict);
}

#[tokio::test]
async fn contract_suite_passes_for_in_process_transport() {
    let api = InProcess::new(Arc::new(InProcessOrders::new()) as Arc<dyn OrdersApi>);
    run_contract_suite(&*api).await;
}

#[tokio::test]
async fn contract_suite_passes_through_registry_binding() {
    let mut registry = ServiceRegistry::new();
    registry
        .register::<dyn OrdersApi>(Arc::new(InProcessOrders::new()))
        .expect("bind orders api");
    let api = registry.get::<dyn OrdersApi>().expect("resolve orders api");
    run_contract_suite(&*api).await;
}

#[test]
fn registry_rejects_duplicate_and_missing_bindings() {
    let mut registry = ServiceRegistry::new();
    registry
        .register::<dyn OrdersApi>(Arc::new(InProcessOrders::new()))
        .expect("bind orders api");
    let err = registry
        .register::<dyn OrdersApi>(Arc::new(InProcessOrders::new()))
        .expect_err("duplicate binding");
    assert!(matches!(err, ServiceError::Duplicate { .. }));

    let empty = ServiceRegistry::new();
    let err = service_err(empty.get::<dyn OrdersApi>());
    assert!(matches!(err, ServiceError::Missing { .. }));
}

#[tokio::test]
async fn builder_binds_service_explicitly() {
    let builder = Rume::new().bind_service::<dyn OrdersApi>(Arc::new(InProcessOrders::new()));
    let api = builder
        .services()
        .get::<dyn OrdersApi>()
        .expect("bound service");
    run_contract_suite(&*api).await;
}

#[tokio::test]
async fn duplicate_service_binding_fails_at_preflight() {
    let builder = Rume::new()
        .bind_service::<dyn OrdersApi>(Arc::new(InProcessOrders::new()))
        .bind_service::<dyn OrdersApi>(Arc::new(InProcessOrders::new()));
    let err = build_err(builder.into_test_parts());
    assert!(matches!(
        err,
        BuildError::Service(ServiceError::Duplicate { .. })
    ));
}

#[tokio::test]
async fn contract_suite_passes_for_http_transport_and_propagates_context() {
    let peer = TestPeer::spawn().await;
    let trace = TraceContext::generate();
    let context = ServiceCallContext::new()
        .with_request_id("req-contract-1")
        .with_trace_context(trace.clone())
        .with_tenant("acme");
    let client = ServiceHttpClient::new(contract_client_config(&peer.base_url)).expect("client");
    let api = HttpOrders { client, context };

    run_contract_suite(&api).await;

    let headers = peer
        .state
        .captured
        .lock()
        .expect("captured headers")
        .clone()
        .expect("headers captured");
    assert_eq!(
        headers.get("traceparent").and_then(|v| v.to_str().ok()),
        Some(trace.traceparent.as_str())
    );
    assert_eq!(
        headers.get("x-request-id").and_then(|v| v.to_str().ok()),
        Some("req-contract-1")
    );
    assert_eq!(
        headers.get("x-tenant-id").and_then(|v| v.to_str().ok()),
        Some("acme")
    );
    assert_eq!(
        headers
            .get("x-service-identity")
            .and_then(|v| v.to_str().ok()),
        Some("orders-contract")
    );
    assert_eq!(
        headers.get("x-api-version").and_then(|v| v.to_str().ok()),
        Some("v1")
    );

    peer.shutdown().await;
}

#[tokio::test]
async fn http_transport_rejects_tenant_mismatch_before_sending() {
    let peer = TestPeer::spawn().await;
    let config = contract_client_config(&peer.base_url)
        .with_expected_tenant("other")
        .expect("valid tenant");
    let client = ServiceHttpClient::new(config).expect("client");

    let err = client
        .get::<Order>(
            "/v1/orders/1",
            &ServiceCallContext::new().with_tenant("acme"),
        )
        .await
        .expect_err("tenant mismatch");
    assert!(matches!(err, ServiceClientError::TenantMismatch { .. }));
    assert_eq!(peer.state.hits.load(Ordering::SeqCst), 0);

    peer.shutdown().await;
}

#[tokio::test]
async fn http_transport_rejects_missing_required_tenant() {
    let peer = TestPeer::spawn().await;
    let client = ServiceHttpClient::new(contract_client_config(&peer.base_url)).expect("client");

    let err = client
        .get::<Order>("/v1/orders/1", &ServiceCallContext::new())
        .await
        .expect_err("missing tenant");
    assert!(matches!(err, ServiceClientError::MissingTenant));
    assert_eq!(peer.state.hits.load(Ordering::SeqCst), 0);

    peer.shutdown().await;
}

#[tokio::test]
async fn http_peer_rejects_mismatched_tenant() {
    let peer = TestPeer::spawn().await;
    let config = ServiceClientConfig::try_new(&peer.base_url, "orders-contract")
        .expect("config")
        // The test peer listens on loopback, which the SSRF guard blocks by default.
        .with_private_networks()
        .with_tenant_requirement(TenantRequirement::Optional);
    let client = ServiceHttpClient::new(config).expect("client");

    let err = client
        .get::<Order>(
            "/v1/orders/1",
            &ServiceCallContext::new().with_tenant("evil"),
        )
        .await
        .expect_err("peer rejects tenant");
    assert!(matches!(
        err,
        ServiceClientError::Status {
            status: StatusCode::FORBIDDEN,
            ..
        }
    ));
    let app_err = AppError::from(err);
    assert!(matches!(app_err, AppError::Forbidden));

    peer.shutdown().await;
}
