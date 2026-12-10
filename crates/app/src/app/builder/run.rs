//! Run drivers for the Rume application builder.
//!
//! Owns the serving and background-role loops, the prepared serve state, and
//! the plain-HTTP graceful shutdown path. Split out of `builder/mod.rs`.

use super::*;

impl<E, C, S> RumeBuilder<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    /// Boots modules, runs only the runtime services matching `role`, waits for
    /// the shutdown signal, drains services, then shuts modules down.
    ///
    /// Used for `worker`, `scheduler`, and `relay` processes. It never binds an
    /// HTTP listener.
    pub(super) async fn run_background_role<F>(
        mut self,
        role: rume_foundation::runtime::RuntimeRole,
        signal: F,
    ) -> Result<(), std::io::Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let resolved = self.prepare_application(false)?;
        let mut on_shutdown = std::mem::take(&mut self.runtime.on_shutdown);
        let on_ready = std::mem::take(&mut self.runtime.on_ready);
        let runtime_services = std::mem::take(&mut self.runtime.runtime_services);
        let shutdown_timeout = self.runtime.shutdown_timeout;
        let shutdown_pre_drain_delay = self.runtime.shutdown_pre_drain_delay;
        let observability_guard = self
            .runtime
            .observability_guard
            .take()
            .or_else(rume_observability::take_global_observability_guard);

        // Why: background roles must run the same preflight the serving path runs
        // (service/package validation, package config defaults and boot hooks,
        // module health-check registration). Building the router is the shared
        // pipeline; the router itself is discarded because this role never binds.
        let ctx = self.ctx.clone();
        let (_router, serve_ctx) = self.build_router_with_resolved(ctx, &resolved.startup)?;

        // Latched shutdown signal shared with startup hooks (`RC-01`).
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let signal_tx = shutdown_tx.clone();
        let signal_handle = tokio::spawn(async move {
            signal.await;
            let _ = signal_tx.send(true);
        });
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _signal_guard = AbortOnDrop(signal_handle);

        if let Err(err) = crate::app::lifecycle::run_startup(
            &serve_ctx,
            &resolved.startup,
            on_ready,
            &mut on_shutdown,
            shutdown_timeout,
            Some(shutdown_rx.clone()),
        )
        .await
        {
            shutdown_observability_guard(observability_guard).await;
            return Err(std::io::Error::other(err.to_string()));
        }

        let mut supervisor = rume_foundation::runtime::RuntimeSupervisor::new();
        for service in runtime_services {
            if role.includes(service.role()) {
                supervisor = supervisor.add_shared(service);
            }
        }
        if supervisor.services().is_empty() {
            tracing::warn!(
                role = role.as_str(),
                "no runtime services registered for this role; process will idle until shutdown"
            );
        }

        let handles = match supervisor.start().await {
            Ok(handles) => handles,
            Err(err) => {
                crate::app::lifecycle::run_shutdown(
                    &serve_ctx,
                    on_shutdown,
                    resolved.shutdown,
                    shutdown_timeout,
                )
                .await;
                shutdown_observability_guard(observability_guard).await;
                return Err(std::io::Error::other(err.to_string()));
            }
        };

        let mut failure_rx = handles.failure_watch();
        let failure_availability = serve_ctx.availability.clone();
        let failure_shutdown = shutdown_tx.clone();
        let failure_task = tokio::spawn(async move {
            if failure_rx.wait_for(|value| value.is_some()).await.is_ok() {
                let service = (*failure_rx.borrow()).unwrap_or("unknown");
                tracing::error!(
                    service,
                    "runtime service exited fatally; refusing traffic and shutting down"
                );
                failure_availability.set(AvailabilityState::RefusingTraffic);
                let _ = failure_shutdown.send(true);
            }
        });
        let _failure_guard = AbortOnDrop(failure_task);

        let _ = shutdown_rx.wait_for(|&shutting_down| shutting_down).await;

        let budget = rume_foundation::runtime::ShutdownBudget::new(shutdown_timeout)
            .with_pre_drain_delay(shutdown_pre_drain_delay);
        budget.pre_drain().await;

        let report = handles.shutdown_with_budget(budget).await;
        if !report.all_drained() {
            tracing::error!(
                failed = ?report.failed().collect::<Vec<_>>(),
                "runtime services failed to drain within the shutdown budget"
            );
        }

        crate::app::lifecycle::run_shutdown(
            &serve_ctx,
            on_shutdown,
            resolved.shutdown,
            budget.remaining(),
        )
        .await;
        // Why: the OTel flush must not outlive the shutdown budget; a hung
        // exporter would otherwise stall worker-role exit past the timeout.
        let otel_budget = rume_foundation::runtime::ShutdownBudget::new(
            budget.phase_slice(rume_foundation::runtime::ShutdownPhase::Otel),
        );
        if let Some(guard) = observability_guard {
            // Why: dropping the guard un-polled would run its synchronous
            // `shutdown()` (block_in_place). Always drive the async flush, even
            // past the slice, and only warn when it exceeds the budget.
            if otel_budget.remaining().is_zero() {
                tracing::warn!(
                    "OTel flush budget exhausted; awaiting the async flush to avoid a blocking drop"
                );
                guard.shutdown_async().await;
            } else if otel_budget.run(guard.shutdown_async()).await.is_none() {
                tracing::warn!("OTel flush exceeded its shutdown slice");
            }
        }
        Ok(())
    }

    pub(super) async fn run_with_bound_listener<F>(
        prepared: PreparedServe<E, C, S>,
        listener: TcpListener,
        signal: F,
    ) -> Result<(), std::io::Error>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let PreparedServe {
            router,
            serve_ctx,
            startup_modules,
            shutdown_modules,
            on_ready,
            mut on_shutdown,
            shutdown_timeout,
            shutdown_pre_drain_delay,
            runtime_services,
            role,
            #[cfg(feature = "tls")]
            tls,
            #[cfg(feature = "realtime")]
            realtime,
            observability_guard,
        } = prepared;

        let addr = listener.local_addr()?;

        // Shutdown signal monitoring for boot hooks and server.
        // Use a watch channel instead of AtomicBool+Notify so the shutdown
        // signal latches: `rx.wait_for()` returns immediately if `send(true)`
        // already happened before the waiter registered, preventing the
        // lost-wakeup hang (RC-01).
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

        let sf_task = shutdown_tx.clone();
        let signal_handle = tokio::spawn(async move {
            signal.await;
            let _ = sf_task.send(true);
        });
        // Why: abort the signal watcher task on any early exit (startup failure,
        // bind/serve error, or cancellation) so it never leaks as a detached task.
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _signal_guard = AbortOnDrop(signal_handle);

        // --- Step 3–6b: Boot, module on_start, application on_ready, and Ready transition ---
        // Why: modules start before background services so shutdown observes the
        // exact reverse (LIFO) order: services drain first, then module hooks.
        if let Err(err) = crate::app::lifecycle::run_startup(
            &serve_ctx,
            &startup_modules,
            on_ready,
            &mut on_shutdown,
            shutdown_timeout,
            Some(shutdown_rx.clone()),
        )
        .await
        {
            // Why: `run_startup` already rolled back the started modules and their
            // hooks, and no background service has started yet.
            shutdown_observability_guard(observability_guard).await;
            return Err(err.into());
        }

        // --- Step 6: Start supervised runtime services after startup hooks ---
        // Why: startup is LIFO, so modules must be up before services start;
        // shutdown then drains services before running module hooks.
        let mut supervisor = rume_foundation::runtime::RuntimeSupervisor::new();
        // Keep the service handles for the early-shutdown signal: each service
        // decides how to stop accepting work before the drain begins.
        let shutdown_services = runtime_services.clone();
        for service in runtime_services {
            if role.includes(service.role()) {
                supervisor = supervisor.add_shared(service);
            }
        }
        let runtime_handles = match supervisor.start().await {
            Ok(handles) => handles,
            Err(err) => {
                tracing::error!(error = %err, "failed to start runtime services; shutting down");
                // Why: every module's `on_start` has already run, so roll them
                // back in reverse order before returning the failure.
                crate::app::lifecycle::run_shutdown(
                    &serve_ctx,
                    on_shutdown,
                    startup_modules,
                    shutdown_timeout,
                )
                .await;
                // Why: keep the failure diagnosable after cleanup (run_shutdown
                // normally resets availability to Unknown).
                serve_ctx.availability.set(AvailabilityState::Broken);
                shutdown_observability_guard(observability_guard).await;
                return Err(std::io::Error::other(err));
            }
        };

        // Observe fatal service exits: refuse traffic and trigger a controlled
        // shutdown instead of serving with a dead background service.
        let mut failure_rx = runtime_handles.failure_watch();
        let failure_availability = serve_ctx.availability.clone();
        let failure_shutdown = shutdown_tx.clone();
        let failure_task = tokio::spawn(async move {
            if failure_rx.wait_for(|value| value.is_some()).await.is_ok() {
                let service = (*failure_rx.borrow()).unwrap_or("unknown");
                tracing::error!(
                    service,
                    "runtime service exited fatally; refusing traffic and shutting down"
                );
                failure_availability.set(AvailabilityState::RefusingTraffic);
                let _ = failure_shutdown.send(true);
            }
        });
        let _failure_guard = AbortOnDrop(failure_task);

        // --- Step 7: Serve traffic with immediate lifecycle & availability transition on shutdown ---
        let shutdown_lifecycle = serve_ctx.lifecycle.clone();
        let shutdown_availability = serve_ctx.availability.clone();
        #[cfg(feature = "realtime")]
        let shutdown_realtime = realtime.clone();
        #[cfg(feature = "realtime")]
        let drain_check_rx = shutdown_rx.clone();
        let (budget_tx, budget_rx) =
            tokio::sync::watch::channel(None::<rume_foundation::runtime::ShutdownBudget>);
        // Why: the HTTP/TLS drain must draw from the same signal-time budget as
        // services and hooks, not start a fresh `shutdown_timeout` after the
        // pre-drain delay already elapsed.
        let serve_budget = budget_rx.clone();
        let drain_timeout = move || {
            serve_budget
                .borrow()
                .as_ref()
                .map_or(shutdown_timeout, |budget| {
                    // Why: cap the HTTP drain at its reserved share so a stalled
                    // request cannot eat the slices services/modules/OTel need.
                    budget
                        .remaining()
                        .min(budget.phase_slice(rume_foundation::runtime::ShutdownPhase::Http))
                })
        };

        let graceful_signal = async move {
            let _ = shutdown_rx.wait_for(|&shutting_down| shutting_down).await;
            tracing::info!(
                "shutdown signal received: transitioning to Terminating / RefusingTraffic"
            );
            // Readiness flips before the pre-drain delay, but the accept loop is
            // still serving because this future has not completed yet.
            shutdown_lifecycle.set(LifecycleState::Terminating);
            shutdown_availability.set(AvailabilityState::RefusingTraffic);

            // One budget for the whole shutdown, created on signal receipt.
            let budget = rume_foundation::runtime::ShutdownBudget::new(shutdown_timeout)
                .with_pre_drain_delay(shutdown_pre_drain_delay);
            let _ = budget_tx.send(Some(budget));
            budget.pre_drain().await;

            // Why: begin_shutdown only broadcasts the shutdown signal so the HTTP/TLS
            // accept loop exits immediately instead of blocking on connection drain.
            for service in &shutdown_services {
                service.begin_shutdown();
            }
            // TODO(T-030-02): remove once RealtimeHub is registered as a service.
            #[cfg(feature = "realtime")]
            if let Some(hub) = shutdown_realtime {
                hub.initiate_shutdown();
            }
        };

        let result = {
            #[cfg(feature = "tls")]
            {
                if let Some(tls_config) = tls {
                    tracing::info!("listening on https://{addr}");
                    rume_http::tls::serve_tls_listener(
                        listener,
                        router.with_state(serve_ctx.clone()),
                        &tls_config,
                        graceful_signal,
                        drain_timeout,
                    )
                    .await
                } else {
                    tracing::info!("listening on http://{addr}");
                    serve_plain_http(
                        listener,
                        router.with_state(serve_ctx.clone()),
                        graceful_signal,
                        drain_timeout,
                    )
                    .await
                }
            }
            #[cfg(not(feature = "tls"))]
            {
                tracing::info!("listening on http://{addr}");
                serve_plain_http(
                    listener,
                    router.with_state(serve_ctx.clone()),
                    graceful_signal,
                    drain_timeout,
                )
                .await
            }
        };

        // --- Step 7b: Drain everything from the budget created on signal receipt ---
        // Why: services, realtime connections, and module hooks previously each
        // received a full `shutdown_timeout`, so total shutdown could be a
        // multiple of it. Reusing the signal-time budget (after the pre-drain
        // already ran while HTTP was still serving) bounds the whole sequence.
        let budget = (*budget_rx.borrow())
            .unwrap_or_else(|| rume_foundation::runtime::ShutdownBudget::new(shutdown_timeout));

        let services_budget = rume_foundation::runtime::ShutdownBudget::new(
            budget
                .phase_slice(rume_foundation::runtime::ShutdownPhase::Services)
                .max(rume_foundation::runtime::MIN_SERVICE_SHUTDOWN),
        );
        let runtime_report = runtime_handles.shutdown_with_budget(services_budget).await;
        if !runtime_report.all_drained() {
            tracing::error!(
                failed = ?runtime_report.failed().collect::<Vec<_>>(),
                "runtime services failed to drain within the shutdown budget"
            );
        }

        // Why the realtime hub stays special-cased here: `RealtimeHub` also
        // implements `RuntimeService`, but the builder must (a) mount it as an
        // `axum::Extension` for handlers, (b) call `initiate_shutdown` as soon as
        // the signal fires so streams stop accepting work, and (c) distinguish a
        // signalled drain (`wait_drained`) from a forced shutdown. A supervised
        // service handle cannot express the Extension mount or that early/late
        // split without changing serve semantics.
        #[cfg(feature = "realtime")]
        if let Some(hub) = realtime {
            let realtime_budget = rume_foundation::runtime::ShutdownBudget::new(
                budget.phase_slice(rume_foundation::runtime::ShutdownPhase::Realtime),
            );
            if *drain_check_rx.borrow() {
                let _ = realtime_budget.run(hub.wait_drained()).await;
            } else {
                let _ = realtime_budget.run(hub.shutdown()).await;
            }
        }

        // --- Step 8: Post-drain shutdown hooks (modules shut down in reverse topological order) ---
        crate::app::lifecycle::run_shutdown(
            &serve_ctx,
            on_shutdown,
            shutdown_modules,
            budget.phase_slice(rume_foundation::runtime::ShutdownPhase::Modules),
        )
        .await;

        // --- Step 9: Flush and shut down the OpenTelemetry guard this app owns, if any (`RC-06`) ---
        // Why: the provider flush must not outlive the shutdown budget either.
        let otel_budget = rume_foundation::runtime::ShutdownBudget::new(
            budget.phase_slice(rume_foundation::runtime::ShutdownPhase::Otel),
        );
        if let Some(guard) = observability_guard {
            // Why: dropping the guard un-polled would run its synchronous
            // `shutdown()` (block_in_place). Always drive the async flush, even
            // past the slice, and only warn when it exceeds the budget.
            if otel_budget.remaining().is_zero() {
                tracing::warn!(
                    "OTel flush budget exhausted; awaiting the async flush to avoid a blocking drop"
                );
                guard.shutdown_async().await;
            } else if otel_budget.run(guard.shutdown_async()).await.is_none() {
                tracing::warn!("OTel flush exceeded its shutdown slice");
            }
        }

        result.map_err(|err| {
            std::io::Error::new(err.kind(), format!("server error on {addr}: {err}"))
        })
    }
}

/// Shuts down an observability guard only when this application owns one.
pub(super) async fn shutdown_observability_guard(
    guard: Option<rume_observability::ObservabilityGuard>,
) {
    if let Some(guard) = guard {
        guard.shutdown_async().await;
    }
}

pub(super) struct PreparedServe<E, C, S>
where
    E: Clone + Send + Sync + 'static,
    C: Clone + Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    pub(super) router: Router<AppContext<E, C, S>>,
    pub(super) serve_ctx: AppContext<E, C, S>,
    pub(super) startup_modules: Vec<Arc<dyn crate::module::Module>>,
    pub(super) shutdown_modules: Vec<Arc<dyn crate::module::Module>>,
    pub(super) on_ready: Vec<ReadyHook<E, C, S>>,
    pub(super) on_shutdown: Vec<ShutdownHook<E, C, S>>,
    pub(super) shutdown_timeout: Duration,
    pub(super) shutdown_pre_drain_delay: Duration,
    pub(super) runtime_services: Vec<Arc<dyn rume_foundation::runtime::RuntimeService>>,
    pub(super) role: rume_foundation::runtime::RuntimeRole,
    #[cfg(feature = "tls")]
    pub(super) tls: Option<rume_http::tls::TlsConfig>,
    #[cfg(feature = "realtime")]
    pub(super) realtime: Option<rume_realtime::realtime::RealtimeHub>,
    pub(super) observability_guard: Option<rume_observability::ObservabilityGuard>,
}

async fn serve_plain_http<F, D>(
    listener: TcpListener,
    app: Router<()>,
    graceful_signal: F,
    drain_timeout: D,
) -> Result<(), std::io::Error>
where
    F: Future<Output = ()> + Send + 'static,
    D: Fn() -> Duration,
{
    // Why: `axum::serve` has no connection cap or header timeout; the shared
    // acceptor applies the same slowloris/flood limits as the TLS path.
    rume_http::transport::serve_plain_listener(
        listener,
        app,
        rume_http::transport::PlainServeConfig::default(),
        graceful_signal,
        drain_timeout,
    )
    .await
}
