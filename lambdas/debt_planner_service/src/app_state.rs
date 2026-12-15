//! Shared Axum application state for `debt_planner_service`.

use std::sync::Arc;

use chrono::{DateTime, Utc};

/// Clock provider injected into [`AppState`] so tests can control UTC timestamps deterministically.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Dependency container shared across `debt_planner_service` handlers.
pub struct AppState<K, L, M, E, O, S, P> {
    pub loan_kind_repo: Arc<K>,
    pub loan_repo: Arc<L>,
    pub membership_reader: Arc<M>,
    pub rate_reader: Arc<E>,
    pub obligations_reader: Arc<O>,
    pub surplus_reader: Arc<S>,
    pub publisher: Arc<P>,
    clock: Clock,
}

impl<K, L, M, E, O, S, P> AppState<K, L, M, E, O, S, P> {
    /// Constructs a new [`AppState`] using the live UTC clock.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        loan_kind_repo: Arc<K>,
        loan_repo: Arc<L>,
        membership_reader: Arc<M>,
        rate_reader: Arc<E>,
        obligations_reader: Arc<O>,
        surplus_reader: Arc<S>,
        publisher: Arc<P>,
    ) -> Self {
        Self::with_clock(
            loan_kind_repo,
            loan_repo,
            membership_reader,
            rate_reader,
            obligations_reader,
            surplus_reader,
            publisher,
            Arc::new(Utc::now),
        )
    }

    /// Constructs a new [`AppState`] with a custom `clock` (used in tests).
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn with_clock(
        loan_kind_repo: Arc<K>,
        loan_repo: Arc<L>,
        membership_reader: Arc<M>,
        rate_reader: Arc<E>,
        obligations_reader: Arc<O>,
        surplus_reader: Arc<S>,
        publisher: Arc<P>,
        clock: Clock,
    ) -> Self {
        Self {
            loan_kind_repo,
            loan_repo,
            membership_reader,
            rate_reader,
            obligations_reader,
            surplus_reader,
            publisher,
            clock,
        }
    }

    /// Current UTC timestamp from the configured clock.
    #[must_use]
    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }
}

impl<K, L, M, E, O, S, P> Clone for AppState<K, L, M, E, O, S, P> {
    fn clone(&self) -> Self {
        Self {
            loan_kind_repo: Arc::clone(&self.loan_kind_repo),
            loan_repo: Arc::clone(&self.loan_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            rate_reader: Arc::clone(&self.rate_reader),
            obligations_reader: Arc::clone(&self.obligations_reader),
            surplus_reader: Arc::clone(&self.surplus_reader),
            publisher: Arc::clone(&self.publisher),
            clock: Arc::clone(&self.clock),
        }
    }
}
