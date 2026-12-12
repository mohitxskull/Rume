use axum::routing::Router;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::{BuildError, RumeBuilder};
use crate::app::context::AppContext;

// Why: the Tower layer signatures are inherently deeply nested; the aliases
// keep the pipeline functions readable.
#[allow(clippy::type_complexity)]
type MiddlewareFn<E, C, S> =
    Box<dyn Fn(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>> + Send + Sync + 'static>;

#[allow(clippy::type_complexity)]
type LayerFn<E, C, S> = Box<
    dyn FnOnce(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>> + Send + Sync + 'static,
>;

/// One declaration-ordered step in the middleware pipeline.
///
/// Steps are stored directly in the builder's `middleware_order` vector so
/// `.layer()`, `.use_middleware()`, and `.use_group()` share one ordered log
/// instead of being applied by three independent loops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AppliedStep {
    /// A deferred Tower layer; its closure lives in `RumeBuilder::layers`.
    Layer,
    /// A middleware alias applied with `.use_middleware()`.
    Middleware(String),
    /// A middleware group applied with `.use_group()`.
    Group(String),
    /// A duplicate `.middleware()` registration, reported when the router is built.
    DuplicateMiddleware(String),
}

/// Errors that can occur when building the middleware stack.
///
/// Rume fails closed: any reference to middleware that hasn't been registered,
/// any duplicate name, or any group containing an unknown member causes
/// [`build_router`](RumeBuilder::build_router) to return an error before the
/// application serves traffic. A misspelled middleware name must never
/// silently result in an unprotected route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiddlewareConfigError {
    /// The same middleware name was registered more than once.
    DuplicateMiddleware {
        /// Duplicated middleware name.
        name: String,
    },
    /// The same group name was defined more than once.
    DuplicateGroup {
        /// Duplicated group name.
        name: String,
    },
    /// `use_middleware` was called with a name that was never registered.
    UnknownMiddleware {
        /// Unknown middleware name.
        name: String,
    },
    /// `use_group` was called with a name that was never defined.
    UnknownGroup {
        /// Unknown group name.
        name: String,
    },
    /// A group lists a member that was never registered as middleware.
    UnknownGroupMember {
        /// Group containing the unknown member.
        group: String,
        /// Unknown middleware member.
        member: String,
    },
}

impl std::fmt::Display for MiddlewareConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MiddlewareConfigError::DuplicateMiddleware { name } => {
                write!(f, "middleware '{name}' is registered more than once")
            }
            MiddlewareConfigError::DuplicateGroup { name } => {
                write!(f, "middleware group '{name}' is defined more than once")
            }
            MiddlewareConfigError::UnknownMiddleware { name } => write!(
                f,
                "middleware '{name}' is marked for application but was never registered with `.middleware()`"
            ),
            MiddlewareConfigError::UnknownGroup { name } => write!(
                f,
                "middleware group '{name}' is marked for application but was never defined with `.group()`"
            ),
            MiddlewareConfigError::UnknownGroupMember { group, member } => write!(
                f,
                "middleware group '{group}' references unknown member '{member}' — register it with `.middleware()` first"
            ),
        }
    }
}

impl std::error::Error for MiddlewareConfigError {}

impl From<MiddlewareConfigError> for std::io::Error {
    fn from(err: MiddlewareConfigError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, err.to_string())
    }
}

impl<E, C, S> RumeBuilder<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    /// Register a named middleware closure by alias (AdonisJS-style).
    ///
    /// The closure wraps the router as a Tower layer. It is not applied yet:
    /// call [`use_middleware`](Self::use_middleware) to mark it for
    /// application. Applied middleware run in declaration order, interleaved
    /// with `.layer()` and `.use_group()` calls.
    ///
    /// Duplicate names are detected when the router is built via
    /// [`build_router`](Self::build_router), which returns a
    /// [`MiddlewareConfigError::DuplicateMiddleware`] error.
    pub fn middleware<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>> + Send + Sync + 'static,
    {
        self.register_middleware(name, f);
        self
    }

    pub(crate) fn register_middleware<F>(&mut self, name: &str, f: F)
    where
        F: Fn(Router<AppContext<E, C, S>>) -> Router<AppContext<E, C, S>> + Send + Sync + 'static,
    {
        if self
            .middleware_pipeline
            .middleware
            .insert(name.to_string(), Box::new(f))
            .is_some()
        {
            // Why: `.middleware()` cannot return an error, so record the duplicate in
            // the pipeline log and fail closed when the router is built.
            self.middleware_pipeline
                .middleware_order
                .push(AppliedStep::DuplicateMiddleware(name.to_string()));
        }
    }

    pub(crate) fn apply_middleware(&mut self, name: &str) {
        // Why: the applied sets keep `.use_middleware()`/`.use_group()` idempotent;
        // the pipeline log records their declaration order.
        if self
            .middleware_pipeline
            .applied_middleware
            .insert(name.to_string())
        {
            self.middleware_pipeline
                .middleware_order
                .push(AppliedStep::Middleware(name.to_string()));
        }
    }

    /// Records a deferred `.layer()` step in the unified pipeline.
    pub(crate) fn record_layer_step(&mut self) {
        self.middleware_pipeline
            .middleware_order
            .push(AppliedStep::Layer);
    }

    /// Marks a registered middleware as applied to the router.
    pub fn use_middleware(mut self, name: &str) -> Self {
        self.apply_middleware(name);
        self
    }

    /// Define a named middleware group by listing registered middleware aliases.
    ///
    /// Defining a group does not apply it yet: call [`use_group`](Self::use_group)
    /// to activate it on the router. On request entry, the group's members execute
    /// in the order listed in `members` (and in reverse order on response exit),
    /// so place middleware that produces request context before members that
    /// consume it.
    ///
    /// Duplicate group names or references to unknown member aliases fail closed
    /// when the router is built via [`build_router`](Self::build_router).
    pub fn group(mut self, name: &str, members: &[&str]) -> Self {
        self.middleware_pipeline.groups_order.push(name.to_string());
        self.middleware_pipeline.groups.insert(
            name.to_string(),
            members.iter().map(|member| member.to_string()).collect(),
        );
        self
    }

    /// Activates a previously defined middleware group.
    pub fn use_group(mut self, name: &str) -> Self {
        if self
            .middleware_pipeline
            .applied_groups
            .insert(name.to_string())
        {
            self.middleware_pipeline
                .middleware_order
                .push(AppliedStep::Group(name.to_string()));
        }
        self
    }
}

/// Validates the declaration-ordered pipeline and every registered group.
pub(crate) fn validate_middleware_config<V>(
    middleware: &BTreeMap<String, V>,
    pipeline: &[AppliedStep],
    groups: &BTreeMap<String, Vec<String>>,
    groups_order: &[String],
    // Why: kept for callers outside this module; the pipeline log now carries
    // applied middleware and groups in declaration order.
    _applied_middleware: &BTreeSet<String>,
    _applied_groups: &BTreeSet<String>,
) -> Result<(), BuildError> {
    let steps = pipeline;

    let mut seen_groups: HashSet<&str> = HashSet::new();
    for name in groups_order {
        if !seen_groups.insert(name.as_str()) {
            return Err(MiddlewareConfigError::DuplicateGroup { name: name.clone() }.into());
        }
    }

    for step in steps {
        match step {
            AppliedStep::DuplicateMiddleware(name) => {
                return Err(
                    MiddlewareConfigError::DuplicateMiddleware { name: name.clone() }.into(),
                );
            }
            AppliedStep::Middleware(name) => {
                if !middleware.contains_key(name.as_str()) {
                    return Err(
                        MiddlewareConfigError::UnknownMiddleware { name: name.clone() }.into(),
                    );
                }
            }
            AppliedStep::Group(name) => {
                let members = groups
                    .get(name.as_str())
                    .ok_or_else(|| MiddlewareConfigError::UnknownGroup { name: name.clone() })?;
                for member in members {
                    if !middleware.contains_key(member.as_str()) {
                        return Err(MiddlewareConfigError::UnknownGroupMember {
                            group: name.clone(),
                            member: member.clone(),
                        }
                        .into());
                    }
                }
            }
            AppliedStep::Layer => {}
        }
    }

    // Why: validate every registered group's members (in declaration order),
    // not only applied groups, matching the documented contract so unused
    // misconfigured groups fail closed at build/inspect time.
    for group_name in groups_order {
        let Some(members) = groups.get(group_name.as_str()) else {
            continue;
        };
        for member in members {
            if !middleware.contains_key(member.as_str()) {
                return Err(MiddlewareConfigError::UnknownGroupMember {
                    group: group_name.clone(),
                    member: member.clone(),
                }
                .into());
            }
        }
    }

    Ok(())
}

/// Applies the unified pipeline to `router` in reverse declaration order.
///
/// Tower layers wrap inner-to-outer, so reversing the declaration log makes
/// request entry follow the exact order in which `.layer()`,
/// `.use_middleware()`, and `.use_group()` were called. Group members are
/// expanded at their group's declaration position, in listed order on entry.
pub(crate) fn apply_middleware_pipeline<E, C, S>(
    mut router: Router<AppContext<E, C, S>>,
    pipeline: &[AppliedStep],
    layers: Vec<LayerFn<E, C, S>>,
    middleware: &BTreeMap<String, MiddlewareFn<E, C, S>>,
    groups: &BTreeMap<String, Vec<String>>,
) -> Result<Router<AppContext<E, C, S>>, BuildError>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    let steps = pipeline;
    let mut layers = layers.into_iter().rev();

    for step in steps.iter().rev() {
        match step {
            AppliedStep::Layer => {
                let layer = layers.next().ok_or_else(|| {
                    BuildError::Startup(
                        "middleware pipeline references a missing deferred layer".into(),
                    )
                })?;
                router = layer(router);
            }
            AppliedStep::Middleware(name) => {
                let mw = middleware.get(name).ok_or_else(|| {
                    MiddlewareConfigError::UnknownMiddleware { name: name.clone() }
                })?;
                router = mw(router);
            }
            AppliedStep::Group(name) => {
                let members = groups
                    .get(name)
                    .ok_or_else(|| MiddlewareConfigError::UnknownGroup { name: name.clone() })?;
                for member in members.iter().rev() {
                    let mw = middleware.get(member).ok_or_else(|| {
                        MiddlewareConfigError::UnknownGroupMember {
                            group: name.clone(),
                            member: member.clone(),
                        }
                    })?;
                    router = mw(router);
                }
            }
            AppliedStep::DuplicateMiddleware(name) => {
                return Err(
                    MiddlewareConfigError::DuplicateMiddleware { name: name.clone() }.into(),
                );
            }
        }
    }

    if layers.next().is_some() {
        return Err(BuildError::Startup(
            "middleware pipeline is missing a declared deferred layer".into(),
        ));
    }

    Ok(router)
}

/// Router whose HTTP cache is already applied (innermost); the only way to
/// reach [`UserPipelineStaged`] is through this stage.
pub(crate) struct CacheStaged<R>(pub(crate) R);

/// Router with the cache applied *and* the user middleware pipeline wrapped
/// around it, so the cache can never move outside a user layer.
pub(crate) struct UserPipelineStaged<R>(R);

/// Router that has passed both pipeline stages.
pub(crate) type StagedRouter<E, C, S> = UserPipelineStaged<Router<AppContext<E, C, S>>>;

impl<E, C, S> CacheStaged<Router<AppContext<E, C, S>>>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    /// Applies the HTTP response cache innermost, before any user layer.
    #[cfg(feature = "http-cache")]
    pub(crate) fn apply_cache(self, cache: Option<rume_http::http_cache::HttpCacheLayer>) -> Self {
        match cache {
            Some(layer) => Self(self.0.layer(layer)),
            None => self,
        }
    }

    /// Wraps the user pipeline around the already cache-staged router.
    pub(crate) fn apply_user_pipeline(
        self,
        pipeline: &[AppliedStep],
        layers: Vec<LayerFn<E, C, S>>,
        middleware: &BTreeMap<String, MiddlewareFn<E, C, S>>,
        groups: &BTreeMap<String, Vec<String>>,
    ) -> Result<StagedRouter<E, C, S>, BuildError> {
        Ok(UserPipelineStaged(apply_middleware_pipeline(
            self.0, pipeline, layers, middleware, groups,
        )?))
    }
}

impl<R> UserPipelineStaged<R> {
    pub(crate) fn into_inner(self) -> R {
        self.0
    }
}

#[cfg(test)]
mod pipeline_tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use rume_http::routing::HealthChecks;
    use tower::ServiceExt as _;

    use crate::app::AppContext;
    use crate::app::paths::ProjectPaths;
    use crate::app::state::Availability;

    use super::RumeBuilder;

    type TestMiddleware =
        Box<dyn Fn(Router<AppContext<(), (), ()>>) -> Router<AppContext<(), (), ()>> + Send + Sync>;

    #[derive(Clone)]
    struct RecordLayer {
        order: Arc<Mutex<Vec<&'static str>>>,
        tag: &'static str,
    }

    impl<S> tower::Layer<S> for RecordLayer {
        type Service = RecordService<S>;

        fn layer(&self, inner: S) -> Self::Service {
            RecordService {
                inner,
                order: Arc::clone(&self.order),
                tag: self.tag,
            }
        }
    }

    #[derive(Clone)]
    struct RecordService<S> {
        inner: S,
        order: Arc<Mutex<Vec<&'static str>>>,
        tag: &'static str,
    }

    impl<S, B> tower::Service<Request<B>> for RecordService<S>
    where
        S: tower::Service<Request<B>>,
    {
        type Response = S::Response;
        type Error = S::Error;
        type Future = S::Future;

        fn poll_ready(
            &mut self,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, req: Request<B>) -> Self::Future {
            self.order.lock().unwrap().push(self.tag);
            self.inner.call(req)
        }
    }

    fn recording_layer(order: &Arc<Mutex<Vec<&'static str>>>, tag: &'static str) -> RecordLayer {
        RecordLayer {
            order: Arc::clone(order),
            tag,
        }
    }

    fn recording_middleware(
        order: Arc<Mutex<Vec<&'static str>>>,
        tag: &'static str,
    ) -> TestMiddleware {
        Box::new(move |router| {
            router.layer(RecordLayer {
                order: Arc::clone(&order),
                tag,
            })
        })
    }

    #[tokio::test]
    async fn layer_middleware_and_group_run_in_declaration_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let ctx = AppContext::new(
            (),
            (),
            ProjectPaths::from_current_dir(),
            Availability::new(),
            HealthChecks::new(),
            (),
        );

        let builder = RumeBuilder::new(ctx.clone())
            .middleware("m1", recording_middleware(Arc::clone(&order), "m1"))
            .middleware("m2", recording_middleware(Arc::clone(&order), "m2"))
            .middleware("m3", recording_middleware(Arc::clone(&order), "m3"))
            .group("g", &["m2", "m3"])
            .get("/test", || async { "ok" })
            .layer(recording_layer(&order, "L1"))
            .use_middleware("m1")
            .use_group("g")
            .layer(recording_layer(&order, "L2"))
            .use_middleware("m3");

        let app = builder
            .build_router(ctx.clone())
            .expect("router builds")
            .with_state(ctx);
        let response = app
            .oneshot(Request::builder().uri("/test").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(*order.lock().unwrap(), ["L1", "m1", "m2", "m3", "L2", "m3"]);
    }
}
