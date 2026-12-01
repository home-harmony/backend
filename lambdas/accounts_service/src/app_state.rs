//! Shared Axum application state for `accounts_service`.

use std::sync::Arc;

/// Dependency container shared across `accounts_service` handlers.
pub struct AppState<R, S, L, M, P> {
    pub repo: Arc<R>,
    pub snapshot_repo: Arc<S>,
    pub delta_reader: Arc<L>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<R, S, L, M, P> AppState<R, S, L, M, P> {
    /// Constructs a new [`AppState`] from account, snapshot, ledger delta, membership, and event ports.
    #[must_use]
    pub fn new(
        repo: Arc<R>,
        snapshot_repo: Arc<S>,
        delta_reader: Arc<L>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            repo,
            snapshot_repo,
            delta_reader,
            membership_reader,
            publisher,
        }
    }
}

impl<R, S, L, M, P> Clone for AppState<R, S, L, M, P> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
            snapshot_repo: Arc::clone(&self.snapshot_repo),
            delta_reader: Arc::clone(&self.delta_reader),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
