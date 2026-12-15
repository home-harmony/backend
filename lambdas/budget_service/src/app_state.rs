//! Shared Axum application state for `budget_service`.

use std::sync::Arc;

use chrono::{DateTime, Utc};

/// Clock provider injected into [`AppState`] so tests can control UTC timestamps deterministically.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Dependency container shared across `budget_service` handlers.
pub struct AppState<B, R, C, E, M, P, S, L, O> {
    pub budget_repo: Arc<B>,
    pub recurring_repo: Arc<R>,
    pub category_repo: Arc<C>,
    pub rate_reader: Arc<E>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
    pub spending_reader: Arc<S>,
    pub loan_reader: Arc<L>,
    pub obligations_reader: Arc<O>,
    clock: Clock,
}

impl<B, R, C, E, M, P, S, L, O> AppState<B, R, C, E, M, P, S, L, O> {
    /// Constructs a new [`AppState`] using the live UTC clock.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        budget_repo: Arc<B>,
        recurring_repo: Arc<R>,
        category_repo: Arc<C>,
        rate_reader: Arc<E>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
        spending_reader: Arc<S>,
        loan_reader: Arc<L>,
        obligations_reader: Arc<O>,
    ) -> Self {
        Self::with_clock(
            budget_repo,
            recurring_repo,
            category_repo,
            rate_reader,
            membership_reader,
            publisher,
            spending_reader,
            loan_reader,
            obligations_reader,
            Arc::new(Utc::now),
        )
    }

    /// Constructs a new [`AppState`] with a custom `clock` (used in tests).
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn with_clock(
        budget_repo: Arc<B>,
        recurring_repo: Arc<R>,
        category_repo: Arc<C>,
        rate_reader: Arc<E>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
        spending_reader: Arc<S>,
        loan_reader: Arc<L>,
        obligations_reader: Arc<O>,
        clock: Clock,
    ) -> Self {
        Self {
            budget_repo,
            recurring_repo,
            category_repo,
            rate_reader,
            membership_reader,
            publisher,
            spending_reader,
            loan_reader,
            obligations_reader,
            clock,
        }
    }

    /// Current UTC timestamp from the configured clock.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }
}

impl<B, R, C, E, M, P, S, L, O> Clone for AppState<B, R, C, E, M, P, S, L, O> {
    fn clone(&self) -> Self {
        Self {
            budget_repo: Arc::clone(&self.budget_repo),
            recurring_repo: Arc::clone(&self.recurring_repo),
            category_repo: Arc::clone(&self.category_repo),
            rate_reader: Arc::clone(&self.rate_reader),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
            spending_reader: Arc::clone(&self.spending_reader),
            loan_reader: Arc::clone(&self.loan_reader),
            obligations_reader: Arc::clone(&self.obligations_reader),
            clock: Arc::clone(&self.clock),
        }
    }
}
