//! Shared Axum application state for `debt_planner_service`.

use std::sync::Arc;

/// Dependency container shared across `debt_planner_service` handlers.
pub struct AppState<K, L, M, P> {
    pub loan_kind_repo: Arc<K>,
    pub loan_repo: Arc<L>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<K, L, M, P> AppState<K, L, M, P> {
    /// Constructs a new [`AppState`] from loan-kind, loan, membership, and event ports.
    #[must_use]
    pub fn new(
        loan_kind_repo: Arc<K>,
        loan_repo: Arc<L>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            loan_kind_repo,
            loan_repo,
            membership_reader,
            publisher,
        }
    }
}

impl<K, L, M, P> Clone for AppState<K, L, M, P> {
    fn clone(&self) -> Self {
        Self {
            loan_kind_repo: Arc::clone(&self.loan_kind_repo),
            loan_repo: Arc::clone(&self.loan_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
