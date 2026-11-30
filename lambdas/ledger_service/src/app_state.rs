//! Shared Axum application state for `ledger_service`.

use std::sync::Arc;

/// Dependency container shared across `ledger_service` handlers.
pub struct AppState<C, T, M, P> {
    pub category_repo: Arc<C>,
    pub tx_repo: Arc<T>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<C, T, M, P> AppState<C, T, M, P> {
    /// Constructs a new [`AppState`] from category/transaction repositories,
    /// membership reader, and event publisher ports.
    #[must_use]
    pub fn new(
        category_repo: Arc<C>,
        tx_repo: Arc<T>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            category_repo,
            tx_repo,
            membership_reader,
            publisher,
        }
    }
}

impl<C, T, M, P> Clone for AppState<C, T, M, P> {
    fn clone(&self) -> Self {
        Self {
            category_repo: Arc::clone(&self.category_repo),
            tx_repo: Arc::clone(&self.tx_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
