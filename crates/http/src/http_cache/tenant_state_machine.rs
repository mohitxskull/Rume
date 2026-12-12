//! Stateful model of the tenant-scoped HTTP cache.
//!
//! The model tracks, per `(tenant, path)`, the response the cache must replay
//! and the next counter the handler would produce. A cached hit must replay the
//! recorded body, a miss (or a post-invalidation read) must execute the handler,
//! and a response must never carry another tenant's identity.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::routing::any;
use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use rume_data::cache::InMemoryCacheBackend;
use rume_foundation::identity::{RequestIdentity, TenantId};
use tokio::runtime::Runtime;
use tower::ServiceExt;

use super::config::HttpCacheConfig;
use super::layer::HttpCacheLayer;
use super::policy::TenantKeyPolicy;

const TENANTS: [&str; 2] = ["tenant-a", "tenant-b"];
const PATHS: [&str; 2] = ["/items", "/orders"];

#[derive(Debug, Clone)]
enum Op {
    Get { tenant: String, path: String },
    Invalidate { tenant: String, path: String },
}

/// Reference state: what each `(tenant, path)` should serve next.
#[derive(Debug, Default, Clone)]
struct Model {
    /// The response body currently cached, if any.
    cached: BTreeMap<(String, String), String>,
    /// The next counter value the handler would return.
    next: BTreeMap<(String, String), u32>,
}

impl Model {
    fn key(tenant: &str, path: &str) -> (String, String) {
        (tenant.to_string(), path.to_string())
    }
}

impl ReferenceStateMachine for Model {
    type State = Self;
    type Transition = Op;

    fn init_state() -> BoxedStrategy<Self::State> {
        Just(Model::default()).boxed()
    }

    fn transitions(_: &Self::State) -> BoxedStrategy<Self::Transition> {
        prop_oneof![
            (0..TENANTS.len(), 0..PATHS.len()).prop_map(|(tenant, path)| Op::Get {
                tenant: TENANTS[tenant].to_string(),
                path: PATHS[path].to_string(),
            }),
            (0..TENANTS.len(), 0..PATHS.len()).prop_map(|(tenant, path)| Op::Invalidate {
                tenant: TENANTS[tenant].to_string(),
                path: PATHS[path].to_string(),
            }),
        ]
        .boxed()
    }

    fn preconditions(_: &Self::State, _: &Self::Transition) -> bool {
        true
    }

    fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
        match transition {
            Op::Get { tenant, path } => {
                let key = Model::key(tenant, path);
                if !state.cached.contains_key(&key) {
                    let next = state.next.entry(key.clone()).or_insert(0);
                    state.cached.insert(key, format!("{tenant}:{path}:{next}"));
                    *next += 1;
                }
            }
            Op::Invalidate { tenant, path } => {
                let key = Model::key(tenant, path);
                state.cached.remove(&key);
                // The mutating request still reaches the handler, so its counter advances.
                *state.next.entry(key).or_insert(0) += 1;
            }
        }
        state
    }
}

struct Sut {
    router: Router,
    runtime: Arc<Runtime>,
}

impl StateMachineTest for Sut {
    type SystemUnderTest = Self;
    type Reference = Model;

    fn init_test(_: &Model) -> Self {
        // One counter per (tenant, path); the handler body embeds it so a stale
        // or foreign cache entry is visible in the response.
        let counters: Arc<Mutex<BTreeMap<(String, String), u32>>> = Arc::default();
        let handler_counters = Arc::clone(&counters);
        let handler = move |req: Request<Body>| {
            let counters = Arc::clone(&handler_counters);
            async move {
                let tenant = req
                    .extensions()
                    .get::<RequestIdentity>()
                    .and_then(RequestIdentity::tenant)
                    .map(|tenant| tenant.as_str().to_string())
                    .unwrap_or_default();
                let path = req.uri().path().to_string();
                let mut counters = counters.lock().unwrap();
                let next = counters.entry((tenant.clone(), path.clone())).or_insert(0);
                let body = format!("{tenant}:{path}:{next}");
                *next += 1;
                body
            }
        };

        let router = Router::new()
            .route("/items", any(handler.clone()))
            .route("/orders", any(handler))
            .layer(HttpCacheLayer::tenant_scoped(
                Arc::new(InMemoryCacheBackend::new()),
                HttpCacheConfig::default(),
                TenantKeyPolicy::new("state-machine").expect("valid namespace"),
            ));

        Self {
            router,
            runtime: Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime"),
            ),
        }
    }

    fn apply(state: Sut, ref_state: &Model, transition: Op) -> Sut {
        let (method, tenant, path) = match transition {
            Op::Get { tenant, path } => (Method::GET, tenant, path),
            Op::Invalidate { tenant, path } => (Method::PUT, tenant, path),
        };

        let mut request = Request::builder()
            .method(method.clone())
            .uri(&path)
            .body(Body::empty())
            .expect("request");
        let mut identity = RequestIdentity::new();
        identity.set_tenant(TenantId::new(tenant.clone()).ok());
        request.extensions_mut().insert(identity);

        let router = state.router.clone();
        let response = state
            .runtime
            .block_on(async move { router.oneshot(request).await.expect("service call") });
        let status = response.status();
        let body = state
            .runtime
            .block_on(to_bytes(response.into_body(), usize::MAX))
            .expect("body");
        let body = String::from_utf8(body.to_vec()).expect("utf-8 body");

        if method == Method::GET {
            assert_eq!(status, StatusCode::OK, "GET must succeed");
            assert!(
                body.starts_with(&tenant),
                "tenant {tenant} observed a foreign response: {body}"
            );
            match ref_state.cached.get(&Model::key(&tenant, &path)) {
                Some(expected) => assert_eq!(
                    &body, expected,
                    "a cached entry must be replayed verbatim for {tenant} {path}"
                ),
                None => {
                    let next = ref_state
                        .next
                        .get(&Model::key(&tenant, &path))
                        .copied()
                        .unwrap_or(0);
                    assert_eq!(
                        body,
                        format!("{tenant}:{path}:{next}"),
                        "a miss must execute the handler for {tenant} {path}"
                    );
                }
            }
        } else {
            assert!(
                status.is_success(),
                "invalidation must succeed, got {status}"
            );
        }
        state
    }
}

prop_state_machine! {
    #[test]
    fn two_tenants_never_share_http_cache_entries(sequential 1..10 => Sut);
}
