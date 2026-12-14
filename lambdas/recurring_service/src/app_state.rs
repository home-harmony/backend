//! Shared Axum application state for `recurring_service`.

use std::sync::Arc;

use chrono::{DateTime, Utc};

/// Source of the request time. Each handler reads it once per request (`IMP-14`); tests pin it.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Dependency container shared across `recurring_service` handlers.
///
/// - `R`: [`domain::recurring::RecurringPaymentRepository`]
/// - `A`: [`domain::ledger::AccountAccessReader`] (payment account lookups, `RC-04`)
/// - `C`: [`domain::ledger::CategoryRepository`] (category lookups, `RC-05`)
/// - `L`: [`domain::recurring::LoanLinkReader`] (insurance link)
/// - `M`: [`domain::family::MembershipReader`] (route authorization)
/// - `P`: [`domain::shared_kernel::EventPublisher`]
pub struct AppState<R, A, C, L, M, P> {
    pub recurring_repo: Arc<R>,
    pub account_reader: Arc<A>,
    pub category_repo: Arc<C>,
    pub loan_link_reader: Arc<L>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
    pub clock: Clock,
}

impl<R, A, C, L, M, P> AppState<R, A, C, L, M, P> {
    /// Constructs a new [`AppState`] reading the system clock.
    #[must_use]
    pub fn new(
        recurring_repo: Arc<R>,
        account_reader: Arc<A>,
        category_repo: Arc<C>,
        loan_link_reader: Arc<L>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            recurring_repo,
            account_reader,
            category_repo,
            loan_link_reader,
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

impl<R, A, C, L, M, P> Clone for AppState<R, A, C, L, M, P> {
    fn clone(&self) -> Self {
        Self {
            recurring_repo: Arc::clone(&self.recurring_repo),
            account_reader: Arc::clone(&self.account_reader),
            category_repo: Arc::clone(&self.category_repo),
            loan_link_reader: Arc::clone(&self.loan_link_reader),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
            clock: Arc::clone(&self.clock),
        }
    }
}
