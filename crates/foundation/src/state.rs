//! Runtime state types: environment, lifecycle, and availability.

use std::future::Future;
use std::sync::Arc;

use crate::sync_compat::{AtomicU8, Ordering};

/// Runtime environment, normalized from `RUME_ENV`/`NODE_ENV`.
///
/// ```
/// use rume_foundation::state::Environment;
///
/// let env = Environment::new("production");
/// assert!(env.in_production());
/// assert!(!env.in_development());
/// ```
#[derive(Debug, Clone)]
pub struct Environment {
    name: String,
}

tokio::task_local! {
    static CURRENT_ENVIRONMENT: Environment;
}

impl Environment {
    /// The fail-closed default used when no environment was supplied.
    pub fn production() -> Self {
        Self::new("production")
    }

    /// Runs `future` with `self` as the request-scoped environment.
    ///
    /// Application middleware scopes the configured environment so error
    /// rendering never has to read process environment variables.
    pub async fn scope<F>(self, future: F) -> F::Output
    where
        F: Future,
    {
        CURRENT_ENVIRONMENT.scope(self, future).await
    }

    /// The environment scoped to the current task, if any.
    pub fn current() -> Option<Self> {
        CURRENT_ENVIRONMENT.try_with(Clone::clone).ok()
    }

    /// The environment used to render errors: the scoped value, else production.
    pub fn for_error_rendering() -> Self {
        Self::current().unwrap_or_else(Self::production)
    }

    /// Reads the environment name from `RUME_ENV`/`NODE_ENV`.
    ///
    /// This is an explicit process boundary; runtime code should use a value
    /// supplied by the application instead.
    pub fn from_env() -> Self {
        Self {
            name: crate::env::resolve_env_name(),
        }
    }

    /// Creates an environment with an explicit name.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// The environment name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this is a development environment.
    pub fn in_development(&self) -> bool {
        matches!(self.name.as_str(), "development" | "dev" | "develop")
    }

    /// Whether this is a production environment.
    pub fn in_production(&self) -> bool {
        matches!(self.name.as_str(), "production" | "prod")
    }

    /// Whether this is a test environment.
    pub fn in_test(&self) -> bool {
        matches!(self.name.as_str(), "test" | "testing")
    }
}

/// How far the application intends to go during startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationMode {
    /// Boot and serve traffic.
    Run,
    /// Boot for inspection/tooling without serving or side effects.
    Inspect,
    /// Boot, execute a registered application task (or list tasks), and shut down cleanly.
    Task,
    /// Collect routes and emit the OpenAPI v3.1 JSON specification without serving.
    OpenApi,
}

/// Lifecycle state of a running application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LifecycleState {
    /// Created but not booted.
    Created = 0,
    /// Booted, startup hooks still running.
    Booted = 1,
    /// Ready to serve traffic.
    Ready = 2,
    /// Shutting down.
    Terminating = 3,
    /// Fully shut down.
    Terminated = 4,
}

/// A shared lifecycle handle.
///
/// ```
/// use rume_foundation::state::{Lifecycle, LifecycleState};
///
/// let lifecycle = Lifecycle::new();
/// assert_eq!(lifecycle.state(), LifecycleState::Created);
/// lifecycle.set(LifecycleState::Ready);
/// assert!(lifecycle.is_ready());
/// ```
#[derive(Clone, Debug)]
pub struct Lifecycle {
    inner: Arc<AtomicU8>,
}

impl Lifecycle {
    /// Creates a lifecycle in the [`LifecycleState::Created`] state.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AtomicU8::new(LifecycleState::Created as u8)),
        }
    }
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl Lifecycle {
    /// The highest valid on-disc value for `LifecycleState` (`Terminated = 4`).
    const MAX_DISCRIMINANT: u8 = LifecycleState::Terminated as u8;

    /// The current lifecycle state.
    pub fn state(&self) -> LifecycleState {
        match self.inner.load(Ordering::SeqCst) {
            0 => LifecycleState::Created,
            1 => LifecycleState::Booted,
            2 => LifecycleState::Ready,
            3 => LifecycleState::Terminating,
            4 => LifecycleState::Terminated,
            // Any stray u8 (e.g. 99, 255) falls back to `Created` instead of
            // pretending to be a real lifecycle state.
            _ => LifecycleState::Created,
        }
    }

    /// Sets the lifecycle state.
    ///
    /// Transitions are monotonic: a lifecycle never moves backwards (for
    /// example `Terminated` can never return to `Ready`), even under
    /// concurrent writers.
    pub fn set(&self, state: LifecycleState) {
        // The type system guarantees only valid variants reach here through
        // safe code, but guard the stored discriminant anyway so an out-of-range
        // u8 can never be observed through `state()`.
        let value = state as u8;
        if value > Self::MAX_DISCRIMINANT {
            return;
        }
        let mut current = self.inner.load(Ordering::SeqCst);
        loop {
            if value < current {
                break;
            }
            match self.inner.compare_exchange_weak(
                current,
                value,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Whether the application is ready to serve traffic.
    pub fn is_ready(&self) -> bool {
        self.state() == LifecycleState::Ready
    }

    /// Whether the application has fully terminated.
    pub fn is_terminated(&self) -> bool {
        self.state() == LifecycleState::Terminated
    }
}

/// Availability state for health/readiness reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AvailabilityState {
    /// Availability has not been determined yet.
    Unknown = 0,
    /// The process is alive.
    Live = 1,
    /// Ready to accept traffic.
    Ready = 2,
    /// Draining: refusing new traffic.
    RefusingTraffic = 3,
    /// Unhealthy.
    Broken = 4,
}

/// A shared availability handle.
///
/// ```
/// use rume_foundation::state::{Availability, AvailabilityState};
///
/// let availability = Availability::new();
/// availability.set(AvailabilityState::Ready);
/// assert!(availability.is_ready());
///
/// // Drain is monotonic: once refusing traffic, Ready is rejected.
/// availability.set(AvailabilityState::RefusingTraffic);
/// availability.set(AvailabilityState::Ready);
/// assert!(!availability.is_ready());
/// ```
#[derive(Clone, Debug)]
pub struct Availability {
    inner: Arc<AtomicU8>,
}

impl Availability {
    /// Creates an availability handle in the [`AvailabilityState::Unknown`] state.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AtomicU8::new(AvailabilityState::Unknown as u8)),
        }
    }
}

impl Default for Availability {
    fn default() -> Self {
        Self::new()
    }
}

impl Availability {
    /// The highest valid on-disc value for `AvailabilityState` (`Broken = 4`).
    const MAX_DISCRIMINANT: u8 = AvailabilityState::Broken as u8;

    /// The current availability state.
    pub fn state(&self) -> AvailabilityState {
        match self.inner.load(Ordering::SeqCst) {
            0 => AvailabilityState::Unknown,
            1 => AvailabilityState::Live,
            2 => AvailabilityState::Ready,
            3 => AvailabilityState::RefusingTraffic,
            4 => AvailabilityState::Broken,
            // Any stray u8 maps to `Unknown`.
            _ => AvailabilityState::Unknown,
        }
    }

    /// Sets the availability state, refusing transitions out of drain or
    /// terminal states.
    pub fn set(&self, state: AvailabilityState) {
        let new_val = state as u8;
        if new_val > Self::MAX_DISCRIMINANT {
            return;
        }

        // Monotonic transition guard: once in a drain or terminal state
        // (RefusingTraffic or Broken), reject every transition to a lower
        // state. This covers Live/Ready directly *and* a detour through
        // Unknown, which would otherwise re-open the path back to Ready and
        // let an in-flight worker bypass drain. `force_set` remains the
        // explicit reset for tests and fixtures.
        let mut curr = self.inner.load(Ordering::SeqCst);
        loop {
            let terminal = curr == AvailabilityState::RefusingTraffic as u8
                || curr == AvailabilityState::Broken as u8;
            if terminal && new_val < curr {
                break;
            }
            match self.inner.compare_exchange_weak(
                curr,
                new_val,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => curr = actual,
            }
        }
    }

    /// Sets the availability state unconditionally, bypassing monotonicity guards.
    /// Intended for diagnostic testing and fixture resets.
    pub fn force_set(&self, state: AvailabilityState) {
        let value = state as u8;
        if value <= Self::MAX_DISCRIMINANT {
            self.inner.store(value, Ordering::SeqCst);
        }
    }

    /// Whether the application is ready to accept traffic.
    pub fn is_ready(&self) -> bool {
        self.state() == AvailabilityState::Ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_normalizes() {
        // Direct construction avoids mutating process env in tests.
        let env = Environment {
            name: "production".to_string(),
        };
        assert!(env.in_production());
        assert!(!env.in_development());
    }

    #[test]
    fn availability_transitions() {
        let availability = Availability::new();
        assert_eq!(availability.state(), AvailabilityState::Unknown);
        availability.set(AvailabilityState::Ready);
        assert!(availability.is_ready());
    }

    #[test]
    fn lifecycle_transitions() {
        let lifecycle = Lifecycle::new();
        assert_eq!(lifecycle.state(), LifecycleState::Created);
        lifecycle.set(LifecycleState::Ready);
        assert!(lifecycle.is_ready());
    }

    #[test]
    fn lifecycle_transitions_are_monotonic() {
        let lifecycle = Lifecycle::new();
        lifecycle.set(LifecycleState::Terminated);
        lifecycle.set(LifecycleState::Ready);
        assert_eq!(lifecycle.state(), LifecycleState::Terminated);

        lifecycle.set(LifecycleState::Booted);
        assert_eq!(lifecycle.state(), LifecycleState::Terminated);
    }

    #[test]
    fn lifecycle_invalid_u8_maps_to_created() {
        // C-C3: an out-of-range u8 discriminant must map to Created, never
        // to a real lifecycle state.
        let lifecycle = Lifecycle::new();
        assert_eq!(lifecycle.state(), LifecycleState::Created);

        // Store an invalid u8 directly (simulating memory corruption).
        lifecycle.inner.store(99, Ordering::SeqCst);
        assert_eq!(lifecycle.state(), LifecycleState::Created);

        lifecycle.inner.store(255, Ordering::SeqCst);
        assert_eq!(lifecycle.state(), LifecycleState::Created);
    }

    #[test]
    fn availability_invalid_u8_maps_to_unknown() {
        // C-C3: an out-of-range u8 discriminant must map to Unknown, never
        // to a real availability state.
        let availability = Availability::new();
        assert_eq!(availability.state(), AvailabilityState::Unknown);

        availability.inner.store(99, Ordering::SeqCst);
        assert_eq!(availability.state(), AvailabilityState::Unknown);

        availability.inner.store(255, Ordering::SeqCst);
        assert_eq!(availability.state(), AvailabilityState::Unknown);
    }

    #[test]
    fn availability_monotonic_transition_guard() {
        let availability = Availability::new();
        availability.set(AvailabilityState::Live);
        assert_eq!(availability.state(), AvailabilityState::Live);

        availability.set(AvailabilityState::Ready);
        assert_eq!(availability.state(), AvailabilityState::Ready);

        // Transition to RefusingTraffic (graceful shutdown)
        availability.set(AvailabilityState::RefusingTraffic);
        assert_eq!(availability.state(), AvailabilityState::RefusingTraffic);

        // Attempting to transition back to Live or Ready via set() is blocked
        availability.set(AvailabilityState::Live);
        assert_eq!(availability.state(), AvailabilityState::RefusingTraffic);

        availability.set(AvailabilityState::Ready);
        assert_eq!(availability.state(), AvailabilityState::RefusingTraffic);

        // Can transition to Broken
        availability.set(AvailabilityState::Broken);
        assert_eq!(availability.state(), AvailabilityState::Broken);

        // Once Broken, cannot transition back
        availability.set(AvailabilityState::Ready);
        assert_eq!(availability.state(), AvailabilityState::Broken);

        // force_set allows test reset
        availability.force_set(AvailabilityState::Ready);
        assert_eq!(availability.state(), AvailabilityState::Ready);
    }
}
