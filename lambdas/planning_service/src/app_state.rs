//! Shared Axum application state for `planning_service`.

use std::sync::Arc;

use chrono::{DateTime, Utc};

/// Source of the request time. Each handler reads it once per request; tests pin it.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Dependency container shared across `planning_service` handlers.
///
/// - `R`: [`domain::planning::SavingsGoalRepository`]
/// - `A`: [`domain::ledger::AccountAccessReader`] (linked/source account lookups, `SG-05`, `SG-14`)
/// - `M`: [`domain::family::MembershipReader`] (route authorization)
/// - `P`: [`domain::shared_kernel::EventPublisher`]
pub struct AppState<R, A, M, P> {
    pub goal_repo: Arc<R>,
    pub account_reader: Arc<A>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
    pub clock: Clock,
}

impl<R, A, M, P> AppState<R, A, M, P> {
    /// Constructs a new [`AppState`] reading the system clock.
    #[must_use]
    pub fn new(
        goal_repo: Arc<R>,
        account_reader: Arc<A>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            goal_repo,
            account_reader,
            membership_reader,
            publisher,
            clock: Arc::new(Utc::now),
        }
    }

    /// Replaces the clock (tests pin "now").
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The current request time.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }
}

impl<R, A, M, P> Clone for AppState<R, A, M, P> {
    fn clone(&self) -> Self {
        Self {
            goal_repo: Arc::clone(&self.goal_repo),
            account_reader: Arc::clone(&self.account_reader),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
            clock: Arc::clone(&self.clock),
        }
    }
}
