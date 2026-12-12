//! Supervised runtime services.
//!
//! A Rume application has a request-serving lifecycle ([`crate::state::Lifecycle`])
//! and, optionally, long-lived background services: job workers, outbox relays,
//! cron schedulers, sweeper loops. They must start in a defined order, report
//! their status, and drain in reverse order during graceful shutdown.
//!
//! [`RuntimeService`] is the contract, [`RuntimeSupervisor`] owns a set of
//! services, and [`RuntimeHandles`] drains them with a bounded total budget.
//! The trait lives in this leaf crate so `rume-messaging`, `rume-http`, and
//! `rume-app` can all participate without a dependency cycle.
//!
//! # Example
//!
//! ```
//! use std::sync::Arc;
//! use std::time::Duration;
//!
//! use rume_foundation::runtime::{
//!     BoxFuture, RuntimeHandle, RuntimeService, RuntimeSupervisor,
//! };
//!
//! #[derive(Debug)]
//! struct Counter;
//!
//! impl RuntimeService for Counter {
//!     fn name(&self) -> &'static str { "counter" }
//!
//!     fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, rume_foundation::runtime::RuntimeError>> {
//!         Box::pin(async {
//!             Ok(RuntimeHandle::new("counter", |_timeout| {
//!                 Box::pin(async { true })
//!             }))
//!         })
//!     }
//! }
//!
//! # async fn example() {
//! let handles = RuntimeSupervisor::new()
//!     .with_service(Counter)
//!     .start()
//!     .await
//!     .expect("starts");
//!
//! let report = handles.shutdown(Duration::from_secs(5)).await;
//! assert!(report.all_drained());
//! # }
//! ```

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::sync::watch;
use tokio::time::Instant;

/// Pinned boxed future used by runtime service contracts.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Default budget used to drain already-started services when a later start fails.
pub const START_FAILURE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// One deadline shared by every phase of application shutdown.
///
/// Runtime services, realtime connection drain, and module hooks all draw from
/// the same budget, including the optional pre-drain delay, so total shutdown
/// never exceeds the configured total. The deadline uses [`tokio::time::Instant`]
/// so it shares one clock domain with every `tokio::time::{sleep, timeout}` it
/// bounds and is deterministic under `tokio::time::pause()`.
#[derive(Debug, Clone, Copy)]
pub struct ShutdownBudget {
    deadline: Instant,
    pre_drain_delay: Duration,
    total: Duration,
}

/// One phase of the shutdown sequence, each with a reserved share of the
/// total budget so a stalled phase cannot starve the phases after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    /// Draining in-flight HTTP/TLS connections.
    Http,
    /// Signalling and draining supervised runtime services.
    Services,
    /// Draining the realtime hub.
    Realtime,
    /// Running module and application `on_shutdown` hooks.
    Modules,
    /// Flushing the async OpenTelemetry providers.
    Otel,
}

impl ShutdownPhase {
    /// Reserved percentage of the total budget.
    const fn weight(self) -> u32 {
        match self {
            Self::Http => 50,
            Self::Services => 25,
            Self::Realtime => 10,
            Self::Modules => 10,
            Self::Otel => 5,
        }
    }
}

/// Guaranteed time to at least poll a runtime service's shutdown closure.
pub const MIN_SERVICE_SHUTDOWN: Duration = Duration::from_millis(250);

impl ShutdownBudget {
    /// Creates a budget of `total` starting now.
    pub fn new(total: Duration) -> Self {
        Self {
            deadline: Instant::now() + total,
            pre_drain_delay: Duration::ZERO,
            total,
        }
    }

    /// Reserved slice for `phase`, capped by the remaining budget.
    ///
    /// Phases run in order; an earlier phase that finished early leaves its
    /// unused time available through [`Self::remaining`], so later phases
    /// naturally inherit the slack.
    pub fn phase_slice(&self, phase: ShutdownPhase) -> Duration {
        let reserved = self.total * phase.weight() / 100;
        reserved.min(self.remaining())
    }

    /// Sets an optional delay applied before any draining starts.
    pub fn with_pre_drain_delay(mut self, delay: Duration) -> Self {
        self.pre_drain_delay = delay;
        self
    }

    /// Time left before the deadline.
    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Whether the budget is exhausted.
    pub fn is_exhausted(&self) -> bool {
        self.remaining().is_zero()
    }

    /// Waits for the configured pre-drain delay, bounded by the remaining budget.
    pub async fn pre_drain(&self) {
        let delay = self.pre_drain_delay.min(self.remaining());
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    /// Runs `future` with whatever remains of the budget.
    pub async fn run<F: Future>(&self, future: F) -> Option<F::Output> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return None;
        }
        tokio::time::timeout(remaining, future).await.ok()
    }
}

/// Observable state of a runtime service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeStatus {
    /// The service is being constructed.
    Starting,
    /// The service is running.
    Running,
    /// The service is draining.
    Draining,
    /// The service has stopped.
    Stopped,
    /// The service failed with a diagnostic.
    Failed(String),
}

/// Bridges a service's background task to its status watch.
///
/// A task holds this guard for its whole lifetime. Dropping it publishes
/// [`RuntimeStatus::Stopped`] when shutdown was requested, or
/// [`RuntimeStatus::Failed`] when the task ends unexpectedly (including panic
/// unwinding). Call [`Self::complete`] on a clean, intentional exit.
#[derive(Debug)]
pub struct RuntimeTaskGuard {
    status: watch::Sender<RuntimeStatus>,
    shutdown: watch::Receiver<bool>,
    completed: bool,
}

impl RuntimeTaskGuard {
    /// Creates a guard publishing into `status` and reading `shutdown`.
    pub fn new(status: watch::Sender<RuntimeStatus>, shutdown: watch::Receiver<bool>) -> Self {
        Self {
            status,
            shutdown,
            completed: false,
        }
    }

    /// Marks the task as cleanly completed and publishes its final status.
    pub fn complete(mut self) {
        self.publish();
        self.completed = true;
    }

    fn publish(&self) {
        // Why: a task that already published a terminal status (an explicit
        // failure message or a clean stop) must not be overwritten by the
        // generic guard message on drop.
        let current = self.status.subscribe().borrow().clone();
        if !matches!(current, RuntimeStatus::Running | RuntimeStatus::Draining) {
            return;
        }
        let status = if *self.shutdown.borrow() {
            RuntimeStatus::Stopped
        } else if std::thread::panicking() {
            RuntimeStatus::Failed("runtime task panicked".to_string())
        } else {
            RuntimeStatus::Failed("runtime task exited unexpectedly".to_string())
        };
        self.status.send_replace(status);
    }
}

impl Drop for RuntimeTaskGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.publish();
        }
    }
}

/// Errors returned while starting a runtime service.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// A service failed to start.
    #[error("runtime service '{service}' failed to start: {message}")]
    Start {
        /// Service name.
        service: &'static str,
        /// Redacted diagnostic.
        message: String,
    },
}

/// Handle to one started runtime service.
///
/// Shutdown is a one-shot boxed future so the handle stays object-safe and
/// `Send`. The service owns whatever join handles it needs.
pub struct RuntimeHandle {
    service: &'static str,
    shutdown: Box<dyn FnOnce(Duration) -> BoxFuture<'static, bool> + Send>,
    status: Option<watch::Receiver<RuntimeStatus>>,
}

impl fmt::Debug for RuntimeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeHandle")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

impl RuntimeHandle {
    /// Creates a handle from a one-shot shutdown closure.
    ///
    /// The closure receives the remaining drain budget and returns `true`
    /// when the service drained cleanly.
    pub fn new<F>(service: &'static str, shutdown: F) -> Self
    where
        F: FnOnce(Duration) -> BoxFuture<'static, bool> + Send + 'static,
    {
        Self {
            service,
            shutdown: Box::new(shutdown),
            status: None,
        }
    }

    /// Attaches a status receiver so the supervisor can observe the service's
    /// exit. Services publish [`RuntimeStatus::Failed`] from a monitor task
    /// when their long-lived future ends unexpectedly.
    pub fn with_status(mut self, status: watch::Receiver<RuntimeStatus>) -> Self {
        self.status = Some(status);
        self
    }

    /// Creates a handle with a status receiver (the monitored constructor
    /// production services should use).
    pub fn monitored<F>(
        service: &'static str,
        shutdown: F,
        status: watch::Receiver<RuntimeStatus>,
    ) -> Self
    where
        F: FnOnce(Duration) -> BoxFuture<'static, bool> + Send + 'static,
    {
        Self::new(service, shutdown).with_status(status)
    }

    /// Name of the service this handle controls.
    pub fn service(&self) -> &'static str {
        self.service
    }

    /// Current reported status, or [`RuntimeStatus::Running`] if unwired.
    pub fn status(&self) -> RuntimeStatus {
        self.status
            .as_ref()
            .map(|status| status.borrow().clone())
            .unwrap_or(RuntimeStatus::Running)
    }

    fn status_receiver(&self) -> Option<watch::Receiver<RuntimeStatus>> {
        self.status.clone()
    }

    /// Drains the service within `timeout`, returning whether it drained cleanly.
    pub async fn shutdown(self, timeout: Duration) -> bool {
        (self.shutdown)(timeout).await
    }
}

/// Role a runtime service belongs to.
///
/// `All` is the default when no role is requested: serve HTTP and run every
/// registered service. `Server` serves HTTP only. The remaining roles run
/// services of that kind without binding a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuntimeRole {
    /// Serve HTTP and run every registered runtime service.
    All,
    /// Serve HTTP only.
    Server,
    /// Background job processing.
    Worker,
    /// Cron scheduling.
    Scheduler,
    /// Transactional outbox relay.
    Relay,
}

impl RuntimeRole {
    /// Stable lowercase name used by `RUME_ROLE` and `--rume-role`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Server => "server",
            Self::Worker => "worker",
            Self::Scheduler => "scheduler",
            Self::Relay => "relay",
        }
    }

    /// Parses a role name (case-insensitive).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "server" | "http" => Some(Self::Server),
            "worker" | "jobs" => Some(Self::Worker),
            "scheduler" | "cron" => Some(Self::Scheduler),
            "relay" | "outbox" => Some(Self::Relay),
            _ => None,
        }
    }

    /// Whether this role binds and serves the HTTP listener.
    pub fn runs_server(self) -> bool {
        matches!(self, Self::All | Self::Server)
    }

    /// Whether a service of `service_role` should run under this role.
    pub fn includes(self, service_role: RuntimeRole) -> bool {
        self == Self::All || self == service_role
    }
}

/// A long-lived service owned by the application runtime.
pub trait RuntimeService: fmt::Debug + Send + Sync + 'static {
    /// Stable service name used in logs, manifests, and ops endpoints.
    fn name(&self) -> &'static str;

    /// Role this service belongs to. Defaults to [`RuntimeRole::Worker`].
    fn role(&self) -> RuntimeRole {
        RuntimeRole::Worker
    }

    /// Called as soon as a shutdown signal is received, before draining.
    ///
    /// Services that must stop accepting new work early (for example a
    /// realtime hub) override this; the default does nothing.
    fn begin_shutdown(&self) {}

    /// Starts the service and returns its drain handle.
    fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>>;

    /// Current status. Defaults to [`RuntimeStatus::Running`].
    fn status(&self) -> RuntimeStatus {
        RuntimeStatus::Running
    }
}

/// A named, read-only diagnostic snapshot exposed by the dev dashboard.
///
/// Probes are values registered on the application builder; there is no
/// global registry. Implementations must redact secrets and bound their output.
pub trait DevProbe: fmt::Debug + Send + Sync + 'static {
    /// Stable probe name used as the URL segment and dashboard label.
    fn name(&self) -> &'static str;

    /// Current snapshot. Must not include secrets or raw backend errors.
    fn snapshot(&self) -> BoxFuture<'_, serde_json::Value>;
}

/// Owns a set of runtime services and starts them in registration order.
#[derive(Default, Clone)]
pub struct RuntimeSupervisor {
    services: Vec<Arc<dyn RuntimeService>>,
}

impl fmt::Debug for RuntimeSupervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeSupervisor")
            .field(
                "services",
                &self.services.iter().map(|s| s.name()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl RuntimeSupervisor {
    /// Creates an empty supervisor.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a service. Start order is registration order; drain reverses it.
    pub fn with_service<S: RuntimeService>(mut self, service: S) -> Self {
        self.services.push(Arc::new(service));
        self
    }

    /// Appends an already-shared service.
    pub fn add_shared(mut self, service: Arc<dyn RuntimeService>) -> Self {
        self.services.push(service);
        self
    }

    /// Registered services in start order.
    pub fn services(&self) -> &[Arc<dyn RuntimeService>] {
        &self.services
    }

    /// Snapshot of each service's status in start order.
    pub fn statuses(&self) -> Vec<(&'static str, RuntimeStatus)> {
        self.services
            .iter()
            .map(|service| (service.name(), service.status()))
            .collect()
    }

    /// Starts every service in order.
    ///
    /// If one fails, services already started are drained in reverse order
    /// with [`START_FAILURE_DRAIN_TIMEOUT`] before the error is returned.
    pub async fn start(&self) -> Result<RuntimeHandles, RuntimeError> {
        let mut handles = Vec::with_capacity(self.services.len());

        for service in &self.services {
            match service.start().await {
                Ok(handle) => handles.push(handle),
                Err(err) => {
                    let report = RuntimeHandles::from_handles(handles)
                        .shutdown(START_FAILURE_DRAIN_TIMEOUT)
                        .await;
                    if !report.all_drained() {
                        tracing::warn!(
                            failed = ?report.failed().collect::<Vec<_>>(),
                            "runtime services did not all drain after a start failure"
                        );
                    }
                    return Err(err);
                }
            }
        }

        Ok(RuntimeHandles::from_handles(handles))
    }
}

/// Handles for a started supervisor. Drains in reverse start order.
#[derive(Debug)]
pub struct RuntimeHandles {
    handles: Vec<RuntimeHandle>,
    /// Monitor tasks observing each service's status; aborted on drop.
    monitors: Vec<tokio::task::JoinHandle<()>>,
    /// First service that reported a fatal exit, if any.
    failure_rx: watch::Receiver<Option<&'static str>>,
}

impl Drop for RuntimeHandles {
    fn drop(&mut self) {
        // Why: a monitor parked on `status.changed()` would otherwise leak for
        // the process lifetime once the handles are gone.
        for monitor in &self.monitors {
            monitor.abort();
        }
    }
}

impl RuntimeHandles {
    /// Builds handles and starts one monitor per service that supplied a
    /// status receiver. A [`RuntimeStatus::Failed`] report is published on the
    /// returned failure watch.
    fn from_handles(handles: Vec<RuntimeHandle>) -> Self {
        let (failure_tx, failure_rx) = watch::channel(None);
        let mut monitors = Vec::new();
        for handle in &handles {
            let Some(mut status) = handle.status_receiver() else {
                continue;
            };
            let failure_tx = failure_tx.clone();
            let service = handle.service();
            monitors.push(tokio::spawn(async move {
                loop {
                    let reported_failure = match &*status.borrow() {
                        RuntimeStatus::Failed(_) => true,
                        RuntimeStatus::Stopped => break,
                        _ => false,
                    };
                    if reported_failure {
                        let _ = failure_tx.send(Some(service));
                        break;
                    }
                    if status.changed().await.is_err() {
                        // Why: a dropped sender without a terminal `Stopped` status
                        // means the service task vanished (panic/abort); report it
                        // as a failure instead of treating it as a clean exit.
                        if !matches!(&*status.borrow(), RuntimeStatus::Stopped) {
                            let _ = failure_tx.send(Some(service));
                        }
                        break;
                    }
                }
            }));
        }
        Self {
            handles,
            monitors,
            failure_rx,
        }
    }

    /// Watch for the first supervised service that exits fatally.
    ///
    /// The value is the service name; `None` means no failure has been
    /// reported yet. The channel closes once every monitor has ended.
    pub fn failure_watch(&self) -> watch::Receiver<Option<&'static str>> {
        self.failure_rx.clone()
    }

    /// Services whose status is currently [`RuntimeStatus::Failed`].
    pub fn failed_services(&self) -> Vec<&'static str> {
        self.handles
            .iter()
            .filter(|handle| matches!(handle.status(), RuntimeStatus::Failed(_)))
            .map(RuntimeHandle::service)
            .collect()
    }

    /// Number of running services.
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    /// Whether there are no running services.
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Drains every service in reverse start order within a shared budget.
    ///
    /// Each service gets the time remaining before the deadline, so the whole
    /// drain is bounded by `timeout` rather than `timeout × services`.
    pub async fn shutdown(self, timeout: Duration) -> RuntimeShutdownReport {
        self.shutdown_with_budget(ShutdownBudget::new(timeout))
            .await
    }

    /// Drains every service in reverse start order from one shared [`ShutdownBudget`].
    ///
    /// Each service receives the time remaining before the budget deadline, so
    /// callers can also spend the same budget on realtime drain and module hooks.
    pub async fn shutdown_with_budget(mut self, budget: ShutdownBudget) -> RuntimeShutdownReport {
        // Why: the budget bounds `tokio::time::timeout`, so it deliberately stays on
        // real monotonic time instead of the injectable `Clock` (which tokio timers
        // do not observe); mixing the two would desynchronize the shared budget.
        let mut outcomes = Vec::with_capacity(self.handles.len());

        while let Some(handle) = self.handles.pop() {
            let service = handle.service();
            let remaining = budget.remaining();

            // Why: every service must at least receive the shutdown signal even
            // when an earlier phase consumed the whole budget.
            let slice = if remaining.is_zero() {
                MIN_SERVICE_SHUTDOWN
            } else {
                remaining
            };
            let drained = tokio::time::timeout(slice, handle.shutdown(remaining))
                .await
                .unwrap_or_default();

            outcomes.push(RuntimeDrainOutcome { service, drained });
        }

        RuntimeShutdownReport { outcomes }
    }
}

/// Outcome for one service during shutdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeDrainOutcome {
    /// Service name.
    pub service: &'static str,
    /// Whether it drained within its share of the budget.
    pub drained: bool,
}

/// Ordered drain results, in shutdown (reverse start) order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeShutdownReport {
    /// One outcome per service.
    pub outcomes: Vec<RuntimeDrainOutcome>,
}

impl RuntimeShutdownReport {
    /// Whether every service drained cleanly.
    pub fn all_drained(&self) -> bool {
        self.outcomes.iter().all(|outcome| outcome.drained)
    }

    /// Services that failed to drain.
    pub fn failed(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.outcomes
            .iter()
            .filter(|outcome| !outcome.drained)
            .map(|outcome| outcome.service)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Clone)]
    struct RecordingService {
        name: &'static str,
        log: Arc<Mutex<Vec<String>>>,
        hang: bool,
    }

    impl RecordingService {
        fn new(name: &'static str, log: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                name,
                log,
                hang: false,
            }
        }

        fn hanging(name: &'static str, log: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                name,
                log,
                hang: true,
            }
        }
    }

    impl RuntimeService for RecordingService {
        fn name(&self) -> &'static str {
            self.name
        }

        fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
            let name = self.name;
            let log = Arc::clone(&self.log);
            let hang = self.hang;
            Box::pin(async move {
                log.lock().unwrap().push(format!("start:{name}"));
                Ok(RuntimeHandle::new(name, move |_timeout| {
                    Box::pin(async move {
                        log.lock().unwrap().push(format!("drain:{name}"));
                        if hang {
                            tokio::time::sleep(Duration::from_secs(3600)).await;
                        }
                        true
                    })
                }))
            })
        }
    }

    #[derive(Debug)]
    struct FailingService;

    impl RuntimeService for FailingService {
        fn name(&self) -> &'static str {
            "failing"
        }

        fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
            Box::pin(async {
                Err(RuntimeError::Start {
                    service: "failing",
                    message: "boom".to_string(),
                })
            })
        }
    }

    #[test]
    fn runtime_roles_parse_and_match() {
        for role in [
            RuntimeRole::All,
            RuntimeRole::Server,
            RuntimeRole::Worker,
            RuntimeRole::Scheduler,
            RuntimeRole::Relay,
        ] {
            assert_eq!(RuntimeRole::parse(role.as_str()), Some(role));
        }
        assert!(RuntimeRole::All.includes(RuntimeRole::Relay));
        assert!(!RuntimeRole::Server.includes(RuntimeRole::Worker));
        assert!(RuntimeRole::Server.runs_server());
        assert!(!RuntimeRole::Worker.runs_server());
    }

    /// Table-driven: a process runs exactly the services whose role it names,
    /// and `All` runs every one.
    #[test]
    fn role_inclusion_matrix_is_exact() {
        let service_roles = [
            RuntimeRole::Server,
            RuntimeRole::Worker,
            RuntimeRole::Scheduler,
            RuntimeRole::Relay,
        ];
        for role in [
            RuntimeRole::All,
            RuntimeRole::Server,
            RuntimeRole::Worker,
            RuntimeRole::Scheduler,
            RuntimeRole::Relay,
        ] {
            for service_role in service_roles {
                let expected = role == RuntimeRole::All || role == service_role;
                assert_eq!(
                    role.includes(service_role),
                    expected,
                    "{role:?} includes {service_role:?}"
                );
            }
            assert_eq!(
                role.runs_server(),
                matches!(role, RuntimeRole::All | RuntimeRole::Server),
                "{role:?} runs the server"
            );
        }
    }

    #[tokio::test]
    async fn starts_in_order_and_drains_in_reverse() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new()
            .with_service(RecordingService::new("a", Arc::clone(&log)))
            .with_service(RecordingService::new("b", Arc::clone(&log)));

        let handles = supervisor.start().await.expect("starts");
        assert_eq!(
            *log.lock().unwrap(),
            vec!["start:a".to_string(), "start:b".to_string()]
        );

        let report = handles.shutdown(Duration::from_secs(5)).await;
        assert!(report.all_drained());
        assert_eq!(
            report
                .outcomes
                .iter()
                .map(|o| o.service)
                .collect::<Vec<_>>(),
            ["b", "a"]
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "start:a".to_string(),
                "start:b".to_string(),
                "drain:b".to_string(),
                "drain:a".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn failed_start_drains_already_started_services() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new()
            .with_service(RecordingService::new("a", Arc::clone(&log)))
            .with_service(FailingService);

        let err = supervisor.start().await.expect_err("must fail");
        assert!(matches!(
            err,
            RuntimeError::Start {
                service: "failing",
                ..
            }
        ));
        assert_eq!(
            *log.lock().unwrap(),
            vec!["start:a".to_string(), "drain:a".to_string()]
        );
    }

    #[derive(Debug)]
    struct EarlyExitService;

    impl RuntimeService for EarlyExitService {
        fn name(&self) -> &'static str {
            "early-exit"
        }

        fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
            Box::pin(async {
                let (status_tx, status_rx) = watch::channel(RuntimeStatus::Running);
                tokio::spawn(async move {
                    let _ = status_tx.send(RuntimeStatus::Failed("exited early".to_string()));
                });
                Ok(
                    RuntimeHandle::new("early-exit", |_timeout| Box::pin(async { true }))
                        .with_status(status_rx),
                )
            })
        }
    }

    #[derive(Debug)]
    struct DroppedStatusService;

    impl RuntimeService for DroppedStatusService {
        fn name(&self) -> &'static str {
            "dropped-status"
        }

        fn start(&self) -> BoxFuture<'_, Result<RuntimeHandle, RuntimeError>> {
            Box::pin(async {
                let (status_tx, status_rx) = watch::channel(RuntimeStatus::Running);
                // Simulates a task that vanished (panic/abort) without publishing
                // a terminal status.
                drop(status_tx);
                Ok(
                    RuntimeHandle::new("dropped-status", |_timeout| Box::pin(async { true }))
                        .with_status(status_rx),
                )
            })
        }
    }

    #[tokio::test]
    async fn dropped_status_channel_without_stopped_is_a_failure() {
        let handles = RuntimeSupervisor::new()
            .with_service(DroppedStatusService)
            .start()
            .await
            .expect("starts");

        let mut failures = handles.failure_watch();
        let failed = failures
            .wait_for(|value| value.is_some())
            .await
            .expect("dropped status must be reported as a failure");
        assert_eq!(*failed, Some("dropped-status"));

        let _ = handles.shutdown(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn early_service_exit_is_published_on_the_failure_watch() {
        let handles = RuntimeSupervisor::new()
            .with_service(EarlyExitService)
            .start()
            .await
            .expect("starts");

        let mut failures = handles.failure_watch();
        let failed = failures
            .wait_for(|value| value.is_some())
            .await
            .expect("failure must be published");
        assert_eq!(*failed, Some("early-exit"));
        assert_eq!(handles.failed_services(), vec!["early-exit"]);

        let _ = handles.shutdown(Duration::from_secs(1)).await;
    }

    #[test]
    fn task_guard_publishes_failed_on_unexpected_exit_and_stopped_on_shutdown() {
        let (status_tx, status_rx) = watch::channel(RuntimeStatus::Running);
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        drop(RuntimeTaskGuard::new(status_tx, shutdown_rx));
        assert!(matches!(&*status_rx.borrow(), RuntimeStatus::Failed(_)));

        let (status_tx, status_rx) = watch::channel(RuntimeStatus::Running);
        let (_shutdown_tx, shutdown_rx) = watch::channel(true);
        drop(RuntimeTaskGuard::new(status_tx, shutdown_rx));
        assert_eq!(&*status_rx.borrow(), &RuntimeStatus::Stopped);
    }

    #[tokio::test]
    async fn shutdown_budget_counts_down_from_the_configured_total() {
        let budget = ShutdownBudget::new(Duration::from_secs(5));
        assert!(!budget.is_exhausted());
        assert!(budget.remaining() <= Duration::from_secs(5));
        assert!(ShutdownBudget::new(Duration::ZERO).is_exhausted());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_budget_is_deterministic_under_tokio_pause() {
        let budget = ShutdownBudget::new(Duration::from_secs(10))
            .with_pre_drain_delay(Duration::from_secs(2));
        budget.pre_drain().await;

        // tokio's paused clock auto-advanced exactly the pre-drain delay.
        assert!(budget.remaining() <= Duration::from_secs(8));
        assert!(budget.remaining() > Duration::from_secs(7));

        // A future longer than the remaining budget is cut off deterministically.
        let outcome = budget
            .run(async {
                tokio::time::sleep(Duration::from_secs(9)).await;
                1
            })
            .await;
        assert_eq!(outcome, None);
    }

    #[test]
    fn shutdown_budget_reserves_phase_slices() {
        let budget = ShutdownBudget::new(Duration::from_secs(10));
        assert_eq!(
            budget.phase_slice(ShutdownPhase::Http),
            Duration::from_secs(5)
        );
        assert_eq!(
            budget.phase_slice(ShutdownPhase::Services),
            Duration::from_millis(2_500)
        );
        assert_eq!(
            budget.phase_slice(ShutdownPhase::Realtime),
            Duration::from_secs(1)
        );
        assert_eq!(
            budget.phase_slice(ShutdownPhase::Modules),
            Duration::from_secs(1)
        );
        assert_eq!(
            budget.phase_slice(ShutdownPhase::Otel),
            Duration::from_millis(500)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn exhausted_budget_still_signals_every_service() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new()
            .with_service(RecordingService::new("a", Arc::clone(&log)))
            .with_service(RecordingService::new("b", Arc::clone(&log)));
        let handles = supervisor.start().await.expect("starts");

        let budget = ShutdownBudget::new(Duration::from_secs(1))
            .with_pre_drain_delay(Duration::from_secs(1));
        budget.pre_drain().await;
        assert!(budget.remaining().is_zero());

        let report = handles.shutdown_with_budget(budget).await;
        assert!(report.all_drained(), "{report:?}");
        let log = log.lock().unwrap();
        assert!(log.iter().any(|entry| entry == "drain:b"), "{log:?}");
        assert!(log.iter().any(|entry| entry == "drain:a"), "{log:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_with_budget_bounds_drain_and_honors_pre_drain_delay() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new()
            .with_service(RecordingService::hanging("slow", Arc::clone(&log)));
        let handles = supervisor.start().await.expect("starts");

        let budget = ShutdownBudget::new(Duration::from_secs(10))
            .with_pre_drain_delay(Duration::from_secs(2));
        budget.pre_drain().await;
        let report = handles.shutdown_with_budget(budget).await;

        assert!(!report.all_drained());
        assert_eq!(report.failed().collect::<Vec<_>>(), ["slow"]);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_budget_is_shared_and_hanging_service_is_reported() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let supervisor = RuntimeSupervisor::new()
            .with_service(RecordingService::hanging("slow", Arc::clone(&log)));

        let handles = supervisor.start().await.expect("starts");
        let report = handles.shutdown(Duration::from_secs(60)).await;

        assert!(!report.all_drained());
        assert_eq!(report.failed().collect::<Vec<_>>(), ["slow"]);
    }

    #[test]
    fn shutdown_phases_have_a_pinned_order_and_weights() {
        use ShutdownPhase::{Http, Modules, Otel, Realtime, Services};
        let phases = [Http, Services, Realtime, Modules, Otel];
        for pair in phases.windows(2) {
            assert!(
                (pair[0] as u8) < (pair[1] as u8),
                "shutdown phase order is a contract: {:?} must precede {:?}",
                pair[0],
                pair[1]
            );
        }
        let total: u32 = phases.into_iter().map(ShutdownPhase::weight).sum();
        assert_eq!(
            total, 100,
            "reserved phase weights must sum to the whole budget"
        );
    }
}
