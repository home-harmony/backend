//! Shared Axum application state for `debt_planner_service`.

use std::sync::Arc;

/// Dependency container shared across `debt_planner_service` handlers.
pub struct AppState<K, L, M, E, O, P> {
    pub loan_kind_repo: Arc<K>,
    pub loan_repo: Arc<L>,
    pub membership_reader: Arc<M>,
    pub rate_reader: Arc<E>,
    pub obligations_reader: Arc<O>,
    pub publisher: Arc<P>,
}

impl<K, L, M, E, O, P> AppState<K, L, M, E, O, P> {
    /// Constructs a new [`AppState`] from loan-kind, loan, membership/currency, FX-rate,
    /// linked-obligation, and event-publisher ports.
    #[must_use]
    pub fn new(
        loan_kind_repo: Arc<K>,
        loan_repo: Arc<L>,
        membership_reader: Arc<M>,
        rate_reader: Arc<E>,
        obligations_reader: Arc<O>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            loan_kind_repo,
            loan_repo,
            membership_reader,
            rate_reader,
            obligations_reader,
            publisher,
        }
    }
}

impl<K, L, M, E, O, P> Clone for AppState<K, L, M, E, O, P> {
    fn clone(&self) -> Self {
        Self {
            loan_kind_repo: Arc::clone(&self.loan_kind_repo),
            loan_repo: Arc::clone(&self.loan_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            rate_reader: Arc::clone(&self.rate_reader),
            obligations_reader: Arc::clone(&self.obligations_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
