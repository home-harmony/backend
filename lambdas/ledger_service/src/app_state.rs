//! Shared Axum application state for `ledger_service`.

use std::sync::Arc;

/// Dependency container shared across `ledger_service` handlers.
pub struct AppState<C, T, M, E, P> {
    pub category_repo: Arc<C>,
    pub tx_repo: Arc<T>,
    pub membership_reader: Arc<M>,
    pub rate_reader: Arc<E>,
    pub publisher: Arc<P>,
}

impl<C, T, M, E, P> AppState<C, T, M, E, P> {
    /// Constructs a new [`AppState`] from category/transaction repositories,
    /// membership/currency reader, exchange-rate reader, and event publisher ports.
    #[must_use]
    pub fn new(
        category_repo: Arc<C>,
        tx_repo: Arc<T>,
        membership_reader: Arc<M>,
        rate_reader: Arc<E>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            category_repo,
            tx_repo,
            membership_reader,
            rate_reader,
            publisher,
        }
    }
}

impl<C, T, M, E, P> Clone for AppState<C, T, M, E, P> {
    fn clone(&self) -> Self {
        Self {
            category_repo: Arc::clone(&self.category_repo),
            tx_repo: Arc::clone(&self.tx_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            rate_reader: Arc::clone(&self.rate_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
