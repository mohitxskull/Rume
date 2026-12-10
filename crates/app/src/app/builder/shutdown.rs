//! Ordered shutdown budget shared by every application run path.

use std::time::Duration;

use rume_foundation::runtime::{MIN_SERVICE_SHUTDOWN, ShutdownBudget, ShutdownPhase};

/// One shutdown budget, sliced by phase in a fixed order.
///
/// Both the serving path and the background-role path use these helpers, so
/// they cannot drift in phase weighting or in the service-drain floor.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShutdownPlan;

impl ShutdownPlan {
    /// Creates the budget for `total`, optionally delaying all draining.
    pub(crate) fn budget(total: Duration, pre_drain_delay: Duration) -> ShutdownBudget {
        ShutdownBudget::new(total).with_pre_drain_delay(pre_drain_delay)
    }

    /// A budget for one phase.
    ///
    /// The service phase gets [`MIN_SERVICE_SHUTDOWN`] even when the slice is
    /// smaller, so at least one poll of every service shutdown closure runs.
    pub(crate) fn phase(budget: &ShutdownBudget, phase: ShutdownPhase) -> ShutdownBudget {
        let slice = budget.phase_slice(phase);
        let slice = if matches!(phase, ShutdownPhase::Services) {
            slice.max(MIN_SERVICE_SHUTDOWN)
        } else {
            slice
        };
        ShutdownBudget::new(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_are_weighted_in_order_and_services_have_a_floor() {
        let budget = ShutdownPlan::budget(Duration::from_secs(100), Duration::ZERO);
        let http = ShutdownPlan::phase(&budget, ShutdownPhase::Http);
        let services = ShutdownPlan::phase(&budget, ShutdownPhase::Services);
        let modules = ShutdownPlan::phase(&budget, ShutdownPhase::Modules);
        let otel = ShutdownPlan::phase(&budget, ShutdownPhase::Otel);

        // Http is reserved 50%, services 25%, modules 10%, otel 5%.
        assert!(http.remaining() > services.remaining());
        assert!(services.remaining() > modules.remaining());
        assert!(modules.remaining() > otel.remaining());

        // A tiny total still gives services the guaranteed poll time.
        let tiny = ShutdownPlan::budget(Duration::from_millis(1), Duration::ZERO);
        assert!(
            ShutdownPlan::phase(&tiny, ShutdownPhase::Services).remaining()
                > MIN_SERVICE_SHUTDOWN / 2
        );
    }

    #[test]
    fn budget_is_the_single_source_of_the_total() {
        let budget = ShutdownPlan::budget(Duration::from_secs(30), Duration::from_millis(5));
        assert!(budget.remaining() <= Duration::from_secs(30));
    }
}
