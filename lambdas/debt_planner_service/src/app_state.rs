//! Shared Axum application state for `debt_planner_service`.

use std::sync::Arc;

/// Dependency container shared across `debt_planner_service` handlers.
pub struct AppState<K, M, P> {
    pub loan_kind_repo: Arc<K>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<K, M, P> AppState<K, M, P> {
    /// Constructs a new [`AppState`] from loan-kind, membership, and event ports.
    #[must_use]
    pub fn new(loan_kind_repo: Arc<K>, membership_reader: Arc<M>, publisher: Arc<P>) -> Self {
        Self {
            loan_kind_repo,
            membership_reader,
            publisher,
        }
    }
}

impl<K, M, P> Clone for AppState<K, M, P> {
    fn clone(&self) -> Self {
        Self {
            loan_kind_repo: Arc::clone(&self.loan_kind_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
