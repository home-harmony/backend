//! Shared Axum application state for `accounts_service`.

use std::sync::Arc;

/// Dependency container shared across `accounts_service` handlers.
pub struct AppState<R, S, B, M, P> {
    pub repo: Arc<R>,
    pub snapshot_repo: Arc<S>,
    pub balance_reader: Arc<B>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<R, S, B, M, P> AppState<R, S, B, M, P> {
    /// Constructs a new [`AppState`] from account, snapshot, balance reader, membership, and event ports.
    #[must_use]
    pub fn new(
        repo: Arc<R>,
        snapshot_repo: Arc<S>,
        balance_reader: Arc<B>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            repo,
            snapshot_repo,
            balance_reader,
            membership_reader,
            publisher,
        }
    }
}

impl<R, S, B, M, P> Clone for AppState<R, S, B, M, P> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
            snapshot_repo: Arc::clone(&self.snapshot_repo),
            balance_reader: Arc::clone(&self.balance_reader),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
