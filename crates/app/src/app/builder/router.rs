use axum::routing::{MethodRouter, Router};

#[cfg(feature = "static-embed")]
use super::PackageAssetMount;
use super::middleware::{CacheStaged, validate_middleware_config};
use super::{
    BuildError, MiddlewarePipeline, PackageState, RumeBuilder, RuntimeConfig, SurfaceConfig,
    TransportConfig,
};
use crate::app::context::AppContext;
#[cfg(feature = "static-embed")]
use crate::package::PackageError;
use rume_http::routing::RouteRegistry;
use std::sync::Arc;

impl<E, C, S> RumeBuilder<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    /// Mount a `GET` route and register its metadata.
    pub fn get<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.route(path, axum::routing::get(handler));
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::GET,
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount a `POST` route and register its metadata.
    pub fn post<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.route(path, axum::routing::post(handler));
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::POST,
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount a `PUT` route and register its metadata.
    pub fn put<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.route(path, axum::routing::put(handler));
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::PUT,
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount a `PATCH` route and register its metadata.
    pub fn patch<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.route(path, axum::routing::patch(handler));
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::PATCH,
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount a `DELETE` route and register its metadata.
    pub fn delete<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.route(path, axum::routing::delete(handler));
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::DELETE,
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount an `ANY` route and register its metadata.
    pub fn any<H, T>(mut self, path: &str, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.route(path, axum::routing::any(handler));
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::from_bytes(b"ANY").unwrap_or(axum::http::Method::GET),
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount a RESTful [`rume_http::routing::Resource`].
    pub fn resource(mut self, resource: rume_http::routing::Resource<AppContext<E, C, S>>) -> Self {
        for r in resource.routes() {
            self.router = self.router.route(&r.path, r.router.clone());
            self.record_route(rume_http::routing::RouteInfo {
                method: r.method.clone(),
                path: r.path.clone(),
                name: Some(r.name.clone()),
                params: r.params.clone(),
                matchers: Vec::new(),
                request_schema: None,
            });
        }
        self
    }

    /// Nest a child [`rume_http::routing::Router`] under a path prefix.
    pub fn nest(
        mut self,
        path: &str,
        router: impl Into<rume_http::routing::Router<AppContext<E, C, S>>>,
    ) -> Self {
        let (axum_router, registry) = router.into().into_parts();
        self.router = self.router.nest(path, axum_router);
        for r in registry.routes() {
            let full_path = rume_http::routing::registry::join_path(path, &r.path);
            let mut params = rume_http::routing::registry::extract_path_params(&full_path);
            for p in &r.params {
                if !params.contains(p) {
                    params.push(p.clone());
                }
            }
            self.record_route(rume_http::routing::RouteInfo {
                method: r.method.clone(),
                path: full_path,
                name: r.name.clone(),
                params,
                matchers: r.matchers.clone(),
                request_schema: r.request_schema.clone(),
            });
        }
        self
    }

    /// Merge another [`rume_http::routing::Router`] into this application.
    pub fn merge(
        mut self,
        router: impl Into<rume_http::routing::Router<AppContext<E, C, S>>>,
    ) -> Self {
        let (axum_router, registry) = router.into().into_parts();
        self.router = self.router.merge(axum_router);
        self.route_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(registry);
        self
    }

    /// Apply a Tower layer to the entire router.
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: tower::Layer<axum::routing::Route> + Clone + Send + Sync + 'static,
        L::Service: tower::Service<axum::extract::Request> + Clone + Send + Sync + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Response:
            axum::response::IntoResponse + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Error:
            Into<std::convert::Infallible> + 'static,
        <L::Service as tower::Service<axum::extract::Request>>::Future: Send + 'static,
    {
        self.middleware_pipeline
            .layers
            .push(Box::new(move |router| router.layer(layer)));
        self.record_layer_step();
        self
    }

    /// Mount a fallback handler for unmatched requests.
    pub fn fallback<H, T>(mut self, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        self.router = self.router.fallback(handler);
        self
    }

    /// Mount a fallback service for unmatched requests.
    pub fn fallback_service<T>(mut self, service: T) -> Self
    where
        T: tower::Service<axum::extract::Request, Error = std::convert::Infallible>
            + Clone
            + Send
            + Sync
            + 'static,
        T::Response: axum::response::IntoResponse + 'static,
        T::Future: Send + 'static,
    {
        self.router = self.router.fallback_service(service);
        self
    }

    /// Mount an arbitrary service under a path.
    pub fn route_service<T>(mut self, path: &str, service: T) -> Self
    where
        T: tower::Service<axum::extract::Request, Error = std::convert::Infallible>
            + Clone
            + Send
            + Sync
            + 'static,
        T::Response: axum::response::IntoResponse + 'static,
        T::Future: Send + 'static,
    {
        self.router = self.router.route_service(path, service);
        self.record_route(rume_http::routing::RouteInfo {
            method: axum::http::Method::from_bytes(b"ANY").unwrap_or(axum::http::Method::GET),
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Add a route to the application.
    ///
    /// The route is mounted on the router and registered into the route
    /// registry with an `UNKNOWN` method marker (since [`MethodRouter`] does
    /// not expose its specific HTTP methods, distinguishing it from `.any()`).
    /// To register explicit HTTP methods with typed metadata for OpenAPI or
    /// `rume list:routes`, use [`RumeBuilder::route_spec`].
    pub fn route(mut self, path: &str, method_router: MethodRouter<AppContext<E, C, S>>) -> Self {
        self.router = self.router.route(path, method_router);
        self.record_route(rume_http::routing::RouteInfo {
            method: rume_http::routing::RouteInfo::unknown_method(),
            path: path.to_string(),
            name: None,
            params: rume_http::routing::registry::extract_path_params(path),
            matchers: Vec::new(),
            request_schema: None,
        });
        self
    }

    /// Mount a [`rume_http::routing::RouteSpec`] with its parameter validation layer and metadata.
    pub fn route_spec<H, T>(mut self, spec: rume_http::routing::RouteSpec, handler: H) -> Self
    where
        H: axum::handler::Handler<T, AppContext<E, C, S>>,
        T: 'static,
    {
        let rume_router = rume_http::routing::Router::new().route_spec(spec, handler);
        let (axum_router, registry) = rume_router.into_parts();
        self.router = self.router.merge(axum_router);
        self.route_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(registry);
        self
    }

    /// Set the [`OpenApiInfo`](rume_http::openapi::OpenApiInfo) metadata used by
    /// [`ApplicationMode::OpenApi`](crate::app::state::ApplicationMode::OpenApi)
    /// when exporting the OpenAPI specification.
    pub fn openapi_info(mut self, info: rume_http::openapi::OpenApiInfo) -> Self {
        self.surface.openapi_info = Some(info);
        self
    }

    /// Mounts an OpenAPI JSON endpoint at the specified path (e.g. `/openapi.json`).
    ///
    /// The specification is generated lazily when requested from the shared route registry,
    /// guaranteeing that routes registered after `.openapi()` and module routes are included.
    pub fn openapi(mut self, path: &str, info: rume_http::openapi::OpenApiInfo) -> Self {
        self.surface.openapi_info = Some(info.clone());
        let registry = Arc::clone(&self.route_registry);
        // Why: every route is registered before the server binds, so the spec is
        // immutable once served; serialize it once and hand out cheap `Bytes`
        // clones instead of rebuilding the whole document per request.
        let cached = Arc::new(std::sync::OnceLock::<axum::body::Bytes>::new());
        self.get(path, move || {
            let reg = Arc::clone(&registry);
            let inf = info.clone();
            let cached = Arc::clone(&cached);
            async move {
                let body = cached.get_or_init(|| {
                    let spec = reg
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .to_openapi(inf);
                    let json = serde_json::to_string(&spec.to_json_value())
                        .unwrap_or_else(|_| "{}".to_string());
                    axum::body::Bytes::from(json)
                });
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body.clone(),
                )
            }
        })
    }

    /// Mounts the OpenAPI documentation UI (Scalar or Swagger UI) at `docs_path`.
    ///
    /// Use this when the OpenAPI JSON spec is mounted separately or served externally.
    pub fn openapi_ui(
        self,
        docs_path: &str,
        config: rume_http::openapi::OpenApiDocsConfig,
    ) -> Self {
        self.merge(rume_http::openapi::openapi_docs_routes(docs_path, config))
    }

    /// Mounts both the OpenAPI JSON specification at `spec_path` and the documentation UI at `docs_path`.
    pub fn openapi_docs(
        self,
        docs_path: &str,
        spec_path: &str,
        info: rume_http::openapi::OpenApiInfo,
        config: rume_http::openapi::OpenApiDocsConfig,
    ) -> Self {
        self.openapi(spec_path, info).openapi_ui(docs_path, config)
    }

    /// Mounts the Prometheus/OpenMetrics scrape endpoint at `path` (e.g. `/metrics`).
    ///
    /// Open by default so it composes cleanly with user middleware (bearer auth, IP
    /// allowlists, or a dedicated admin listener). Content-negotiates OpenMetrics 1.0
    /// when `Accept` contains `application/openmetrics-text`; defaults to Prometheus 0.0.4.
    #[cfg(feature = "metrics")]
    pub fn metrics(
        self,
        path: &str,
        registry: rume_observability::MetricsRegistry,
    ) -> Result<Self, rume_http::routing::MountPathError> {
        let path = rume_http::routing::normalize_mount_path(path)?;
        Ok(
            self.get(&path, move |headers: axum::http::HeaderMap| {
                let reg = registry.clone();
                async move {
                    rume_http::routing::metrics_handler(axum::extract::State(reg), headers).await
                }
            }),
        )
    }

    /// Build the Axum [`Router`] with all module routes, middleware, and
    /// observability layers applied.
    ///
    /// The explicit `ctx` argument is bound as the Axum state for all mounted
    /// handlers (rather than `self.ctx`). If you mutated builder state via
    /// `.state(...)` and pass a separate retained `AppContext` here, mounted
    /// handlers will observe the `ctx` passed to `build_router`.
    pub fn build_router(
        self,
        ctx: AppContext<E, C, S>,
    ) -> Result<Router<AppContext<E, C, S>>, BuildError> {
        Ok(self.build_router_with_ctx(ctx)?.0)
    }

    /// Build the router and return the finalized [`AppContext`] carrying all
    /// module-registered routes and health checks.
    fn build_router_with_ctx(
        mut self,
        ctx: AppContext<E, C, S>,
    ) -> Result<BuiltRouterWithCtx<E, C, S>, BuildError> {
        // Why: config defaults and health-check registration mutate the context
        // that will be bound as state, so run the shared preflight against the
        // caller-provided context rather than the builder's original clone.
        // Explicit bindings already made on the builder's context are merged in
        // (caller entries win) instead of being silently discarded.
        let mut ctx = ctx;
        ctx.services
            .merge_from(std::mem::take(&mut self.ctx.services));
        ctx.health_checks
            .merge(std::mem::take(&mut self.ctx.health_checks));
        self.ctx = ctx;
        let resolved = self.prepare_application(false)?;
        let ctx = self.ctx.clone();
        self.build_router_with_resolved(ctx, &resolved.startup)
    }

    /// Build the router using a pre-resolved module startup order so callers like
    /// `prepare_serve` and `into_test_parts` resolve the module graph exactly once.
    pub(crate) fn build_router_with_resolved(
        self,
        mut ctx: AppContext<E, C, S>,
        startup_modules: &[Arc<dyn crate::module::Module>],
    ) -> Result<BuiltRouterWithCtx<E, C, S>, BuildError> {
        #[cfg(feature = "dev")]
        let effective_role = self.effective_role();
        let RumeBuilder {
            router,
            route_registry,
            transport:
                TransportConfig {
                    body_limit,
                    cors,
                    compression,
                    redaction,
                    ..
                },
            middleware_pipeline:
                MiddlewarePipeline {
                    middleware,
                    middleware_order,
                    groups,
                    groups_order,
                    applied_middleware,
                    applied_groups,
                    layers,
                    #[cfg(feature = "http-cache")]
                    http_cache,
                },
            #[cfg(any(feature = "ops", feature = "dev"))]
            manifest_extras,
            package_state:
                PackageState {
                    #[cfg(any(feature = "ops", feature = "dev"))]
                    packages,
                    #[cfg(feature = "static-embed")]
                    package_assets,
                    ..
                },
            surface:
                SurfaceConfig {
                    #[cfg(feature = "realtime")]
                    realtime,
                    #[cfg(feature = "ops")]
                    ops,
                    #[cfg(feature = "dev")]
                    dev,
                    #[cfg(feature = "dev")]
                    dev_probes,
                    ..
                },
            runtime:
                RuntimeConfig {
                    #[cfg(any(feature = "ops", feature = "dev"))]
                    tasks,
                    environment,
                    ..
                },
            ..
        } = self;

        let resolved_environment =
            environment.unwrap_or_else(rume_foundation::state::Environment::for_error_rendering);

        // --- Step 1: Module preflight & route mounting ---
        // Service/package validation, config defaults, health-check registration,
        // and package boot hooks already ran in `prepare_application`.
        let app_routes = route_registry
            .read()
            .map_err(|_| BuildError::RouteRegistryPoisoned)?
            .clone();
        #[cfg_attr(not(any(feature = "ops", feature = "dev")), allow(unused_variables))]
        let (module_axum, module_routes, owners) =
            collect_and_validate_routes(startup_modules, &app_routes)?;

        let router = merge_module_router(router, module_axum)?;
        {
            let mut reg = route_registry
                .write()
                .map_err(|_| BuildError::RouteRegistryPoisoned)?;
            reg.extend(module_routes);
            ctx.route_registry = std::sync::Arc::new(reg.clone());
        }

        // Package assets are mounted last, under `/vendor/<namespace>`, after
        // every application and module route is known. A namespace that
        // overlaps any route fails closed instead of silently shadowing it.
        #[cfg(feature = "static-embed")]
        let router = {
            validate_package_asset_routes(&package_assets, &ctx.route_registry)?;
            let mut router = router;
            for asset in package_assets {
                router = router.nest(&format!("/vendor/{}", asset.namespace), asset.router);
            }
            router
        };

        // --- Step 2: Validation phase (fail closed, before any middleware wraps) ---
        validate_middleware_config(
            &middleware,
            &middleware_order,
            &groups,
            &groups_order,
            &applied_middleware,
            &applied_groups,
        )?;
        let cors_layer = cors
            .as_ref()
            .map(rume_http::transport::CorsConfig::build_layer)
            .transpose()?;

        // --- Step 3: Application phase: all references are now known valid ---
        //
        // Every `.layer()`, `.use_middleware()`, and `.use_group()` call recorded
        // its position in one ordered pipeline. Tower layers wrap inner-to-outer,
        // so `apply_middleware_pipeline` applies the log in reverse: request entry
        // then follows the exact declaration order (group members expand at the
        // group's position, in listed order).
        //
        // Capture and record MatchedPath on the active tracing span if routes are present
        let router = if !ctx.route_registry.is_empty() {
            router.route_layer(axum::middleware::from_fn(
                |req: axum::extract::Request, next: axum::middleware::Next| async move {
                    if let Some(mp) = req
                        .extensions()
                        .get::<axum::extract::MatchedPath>()
                        .cloned()
                    {
                        tracing::Span::current().record("route", mp.as_str());
                        let mut resp = next.run(req).await;
                        resp.extensions_mut().insert(mp);
                        resp
                    } else {
                        next.run(req).await
                    }
                },
            ))
        } else {
            router
        };

        // Why: state is bound exactly once by the terminal caller (`run` serves
        // `router.with_state(serve_ctx)`; `into_test_parts` binds the finalized
        // ctx). Binding here too double-applied `with_state` and snapshotted a
        // second copy of `RouteRegistry`/`HealthChecks`.

        // 0a/0b. The cache is applied innermost and the user pipeline wraps it.
        // `CacheStaged`/`UserPipelineStaged` make that order a property of the
        // value's type: there is no way to apply a user layer to an unstaged
        // router, so `TenantLayer` and auth middleware always run before cache
        // key derivation.
        #[cfg(feature = "http-cache")]
        let router = CacheStaged(router).apply_cache(http_cache);
        #[cfg(not(feature = "http-cache"))]
        let router = CacheStaged(router);
        let mut router = router
            .apply_user_pipeline(&middleware_order, layers, &middleware, &groups)?
            .into_inner();

        // 2b. Mount protected ops and dev instrumentation outside user middleware but
        // inside the framework transport layers. Both have their own authentication and
        // must not be gated by tenant/auth middleware.
        #[cfg(any(feature = "ops", feature = "dev"))]
        {
            #[cfg(all(feature = "ops", feature = "dev"))]
            let mount_surfaces = ops.is_some() || dev.is_some();
            #[cfg(all(feature = "ops", not(feature = "dev")))]
            let mount_surfaces = ops.is_some();
            #[cfg(all(feature = "dev", not(feature = "ops")))]
            let mount_surfaces = dev.is_some();

            if mount_surfaces {
                let modules = super::inspect::module_entries(startup_modules, &owners);
                let tasks = super::inspect::task_entries(&tasks.list());
                let manifest = super::inspect::assemble(
                    &ctx.paths,
                    &modules,
                    &packages,
                    &tasks,
                    ctx.route_registry.routes(),
                    &owners,
                    &manifest_extras,
                    &|key| std::env::var(key).ok(),
                )
                .map_err(|err| BuildError::Ops(err.to_string()))?;

                #[cfg(feature = "ops")]
                if let Some(ops) = ops {
                    let base = ops.path().to_string();
                    ensure_reserved_path_free(&ctx, &base, "ops")?;

                    let state = crate::app::ops::OpsState::new(
                        manifest.clone(),
                        ctx.availability.clone(),
                        ctx.lifecycle.clone(),
                        ctx.health_checks.clone(),
                        resolved_environment.clone(),
                    );
                    let ops_router = crate::app::ops::router(ops, state)
                        .map_err(|err| BuildError::Ops(err.to_string()))?;
                    router = router.merge(ops_router);
                }

                #[cfg(feature = "dev")]
                if let Some(dev) = dev {
                    let base = dev.path().to_string();
                    ensure_reserved_path_free(&ctx, &base, "dev")?;

                    let mut probes = std::collections::BTreeMap::new();
                    for probe in dev_probes {
                        let name = probe.name();
                        if probes.insert(name, probe).is_some() {
                            return Err(BuildError::Dev(format!("duplicate dev probe '{name}'")));
                        }
                    }

                    let surface = crate::app::dev::DevSurfaceConfig::new(effective_role, base)
                        .with_capacity(dev.capacity())
                        .with_probes(probes);
                    let state = crate::app::dev::DevState::new(
                        manifest,
                        ctx.availability.clone(),
                        ctx.lifecycle.clone(),
                        ctx.health_checks.clone(),
                        surface,
                        resolved_environment.clone(),
                    );
                    let dev_router =
                        crate::app::dev::router(dev, state.clone(), &resolved_environment)
                            .map_err(|err| BuildError::Dev(err.to_string()))?;
                    router = router.merge(dev_router);
                    router = router.layer(axum::middleware::from_fn_with_state(
                        state,
                        crate::app::dev::record_request,
                    ));
                }
            }
        }

        // 3. Apply the 4-layer framework transport & observability onion.
        //
        // Why: Axum's `Router::layer` wraps inner -> outer, so request entry runs
        // Compression -> Observability -> CORS -> BodyLimit -> DefaultBodyLimit::disable ->
        // user middleware -> handlers, and response exit unwinds in reverse:
        //   1. `DefaultBodyLimit::disable()` + `BodyLimitLayer`: disabling Axum's
        //      extractor-level 2 MiB default makes `BodyLimitLayer` the single source of
        //      truth so `.body_limit(> 2 MiB)` works on `Json`/`Bytes`/`String` extractors
        //      and `.without_body_limit()` genuinely removes the cap, while rejecting
        //      oversized payloads before user middleware executes.
        //   2. `CorsLayer`: sits outside `BodyLimitLayer` so `OPTIONS` preflights
        //      short-circuit before body limits and user middleware, and `413` / error
        //      responses still receive `Access-Control-Allow-Origin` headers.
        //   3. `ObservabilityLayer`: traces/logs every request (including preflights and
        //      `413`s), attaches `X-Request-ID`, and inspects uncompressed
        //      `application/problem+json` bodies to inject `request_id`.
        //   4. `CompressionLayer` (outermost): compresses responses only after
        //      `ObservabilityLayer` has injected `request_id` into JSON bodies, and
        //      appends `Vary: accept-encoding` without clobbering `Vary: origin`.
        //   0. `CatchPanicLayer`: sits inside `BodyLimitLayer`/`CorsLayer`/`ObservabilityLayer`
        //      so handler panics are caught, logged, and converted into a redacted 500
        //      `application/problem+json` response that still receives CORS headers and
        //      `request_id` injection.
        router = router.layer(tower_http::catch_panic::CatchPanicLayer::custom(
            |err: Box<dyn std::any::Any + Send + 'static>| {
                let detail = err
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| err.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic payload");
                tracing::error!(panic = %detail, "request handler panicked");
                axum::response::IntoResponse::into_response(rume_foundation::AppError::internal(
                    "request handler panicked",
                ))
            },
        ));
        router = router.layer(axum::extract::DefaultBodyLimit::disable());
        if let Some(max_bytes) = body_limit {
            router =
                router.layer(rume_http::transport::BodyLimitConfig::new(max_bytes).build_layer());
        }
        if let Some(cors_layer) = cors_layer {
            router = router.layer(cors_layer);
        }
        let observability_layer = match redaction {
            Some(cfg) => crate::app::observability::ObservabilityLayer::with_redaction(cfg),
            None => crate::app::observability::ObservabilityLayer::new(),
        };
        router = router.layer(observability_layer);
        if let Some(compression_cfg) = compression {
            router = router.layer(compression_cfg.build_layer());
        }
        #[cfg(feature = "realtime")]
        if let Some(hub) = realtime {
            router = router.layer(axum::Extension(hub));
        }

        // Outermost layer: scope the application's configured environment for
        // the whole request so `AppError::into_response` never has to read the
        // process environment. Absent an injected value we fail closed.
        router = router.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let environment = resolved_environment.clone();
                async move { environment.scope(next.run(req)).await }
            },
        ));

        Ok((router, ctx))
    }
}

type BuiltRouterWithCtx<E, C, S> = (Router<AppContext<E, C, S>>, AppContext<E, C, S>);

/// Rejects package asset namespaces that overlap an application or module route.
#[cfg(feature = "static-embed")]
fn validate_package_asset_routes<E, C, S>(
    assets: &[PackageAssetMount<E, C, S>],
    registry: &RouteRegistry,
) -> Result<(), BuildError>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    for asset in assets {
        let base = format!("/vendor/{}", asset.namespace);
        let prefix = format!("{base}/");
        if let Some(route) = registry
            .routes()
            .iter()
            .find(|route| route.path == base || route.path.starts_with(&prefix))
        {
            return Err(BuildError::Package(PackageError::AssetRouteCollision {
                package: asset.package.clone(),
                namespace: asset.namespace.clone(),
                path: route.path.clone(),
            }));
        }
    }
    Ok(())
}

/// Rejects mounting a reserved surface under a path already owned by a route.
#[cfg_attr(not(any(feature = "ops", feature = "dev")), allow(dead_code))]
fn ensure_reserved_path_free<E, C, S>(
    ctx: &AppContext<E, C, S>,
    base: &str,
    surface: &str,
) -> Result<(), BuildError>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    if ctx
        .route_registry
        .routes()
        .iter()
        .any(|route| route.path == base || route.path.starts_with(&format!("{base}/")))
    {
        let message = format!("{surface} path '{base}' collides with a registered route");
        return Err(if surface == "dev" {
            BuildError::Dev(message)
        } else {
            BuildError::Ops(message)
        });
    }
    Ok(())
}

/// Route ownership keyed by module name: each entry lists the
/// `(method, path)` pairs the module registered.
pub(crate) type ModuleRouteOwners = std::collections::BTreeMap<String, Vec<(String, String)>>;

pub(crate) fn collect_and_validate_routes(
    startup_modules: &[Arc<dyn crate::module::Module>],
    app_routes: &RouteRegistry,
) -> Result<(axum::Router<()>, RouteRegistry, ModuleRouteOwners), BuildError> {
    let mut module_axum = axum::Router::new();
    let mut module_routes = RouteRegistry::new();
    let mut seen_routes: Vec<(String, String)> = Vec::new();
    let mut owners: ModuleRouteOwners = std::collections::BTreeMap::new();

    // Register module routes FIRST: they must occupy `seen_routes` before
    // app routes are read from `route_registry`, so that module routes
    // participate in duplicate-route detection (App M4) instead of being
    // invisible to it.
    for m in startup_modules {
        let single_mod_router = m.register_routes(rume_http::routing::Router::new());
        let (axum_r, routes) = single_mod_router.into_parts();
        let owned = owners.entry(m.name().to_string()).or_default();
        for r in routes.routes() {
            check_and_record_route(&mut seen_routes, r)?;
            owned.push((r.method.as_str().to_string(), r.path.clone()));
        }
        module_axum = merge_module_router(module_axum, axum_r)?;
        module_routes.extend(routes);
    }

    // Then read app routes into `seen_routes`. Module routes are already
    // present, so app/module collisions are caught fail-closed; app routes
    // are checked against each other as they are recorded.
    for r in app_routes.routes() {
        check_and_record_route(&mut seen_routes, r)?;
    }

    Ok((module_axum, module_routes, owners))
}

/// Merge a module router onto a target router, catching Axum's overlapping-route
/// panic and converting it into a typed [`BuildError::DuplicateRoute`].
pub(crate) fn merge_module_router<S>(
    router: Router<S>,
    module_axum: axum::Router<()>,
) -> Result<Router<S>, BuildError>
where
    S: Clone + Send + Sync + 'static,
{
    let adapted: Router<S> = module_axum.with_state(());
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| router.merge(adapted))).map_err(
        |payload| {
            let msg = if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else if let Some(s) = payload.downcast_ref::<&str>() {
                s
            } else {
                "overlapping route detected during router merge"
            };
            parse_axum_merge_conflict(msg)
        },
    )
}

fn parse_axum_merge_conflict(msg: &str) -> BuildError {
    if let Some((_, rest)) = msg.split_once("Handler for `")
        && let Some((sig, _)) = rest.split_once('`')
        && let Some((method, path)) = sig.split_once(' ')
    {
        return BuildError::DuplicateRoute {
            method: method.to_string(),
            path: path.to_string(),
        };
    }
    BuildError::DuplicateRoute {
        method: rume_http::routing::RouteInfo::UNKNOWN_METHOD.to_string(),
        path: msg.to_string(),
    }
}

/// Normalize route capture segments (e.g. `{id}`, `{user_id}`, `:id` -> `{}`,
/// `{*rest}` -> `{*}`) so structurally equivalent route templates are detected
/// as duplicates regardless of parameter names.
pub(crate) fn normalize_route_template(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with("{*") && segment.ends_with('}') && segment.len() > 3 {
                "{*}"
            } else if (segment.starts_with('{') && segment.ends_with('}') && segment.len() > 2)
                || (segment.starts_with(':') && segment.len() > 1)
            {
                "{}"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn methods_conflict(existing: &str, new: &str) -> bool {
    if existing == "ANY" || new == "ANY" {
        return true;
    }
    if existing == rume_http::routing::RouteInfo::UNKNOWN_METHOD
        || new == rume_http::routing::RouteInfo::UNKNOWN_METHOD
    {
        return false;
    }
    existing == new
}

fn check_and_record_route(
    seen_routes: &mut Vec<(String, String)>,
    route: &rume_http::routing::RouteInfo,
) -> Result<(), BuildError> {
    let new_method = route.method.to_string();
    let normalized_path = normalize_route_template(&route.path);
    if seen_routes.iter().any(|(existing_method, existing_path)| {
        existing_path == &normalized_path && methods_conflict(existing_method, &new_method)
    }) {
        return Err(BuildError::DuplicateRoute {
            method: new_method,
            path: route.path.clone(),
        });
    }
    seen_routes.push((new_method, normalized_path));
    Ok(())
}

#[cfg(test)]
mod catch_panic_tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt as _;

    use crate::app::AppContext;
    use crate::app::builder::RumeBuilder;
    use crate::app::paths::ProjectPaths;
    use crate::app::state::Availability;
    use rume_http::routing::HealthChecks;

    #[tokio::test]
    async fn panicking_handler_returns_redacted_500_problem_json() {
        let ctx = AppContext::new(
            (),
            (),
            ProjectPaths::from_current_dir(),
            Availability::new(),
            HealthChecks::new(),
            (),
        );
        let router = RumeBuilder::new(ctx.clone())
            .get("/boom", || async {
                panic!("sensitive internal secret: db-password-123");
                #[allow(unreachable_code)]
                "never"
            })
            .build_router(ctx.clone())
            .expect("router should build")
            .with_state(ctx);

        let res = router
            .oneshot(Request::builder().uri("/boom").body(Body::empty()).unwrap())
            .await
            .expect("request should not fail");

        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.starts_with("application/problem+json"),
            "expected application/problem+json, got {content_type}"
        );
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            !text.contains("db-password-123"),
            "panic payload must not leak into HTTP response: {text}"
        );
    }
}
