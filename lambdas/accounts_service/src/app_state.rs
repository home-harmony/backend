//! Shared Axum application state for `accounts_service`.

use std::sync::Arc;

/// Dependency container shared across `accounts_service` handlers.
pub struct AppState<R, S, M, P> {
    pub repo: Arc<R>,
    /// Watermarked snapshots plus the single-transaction balance read (ADR-0006, `R10`).
    pub snapshot_repo: Arc<S>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<R, S, M, P> AppState<R, S, M, P> {
    /// Constructs a new [`AppState`] from account, snapshot, membership, and event ports.
    #[must_use]
    pub fn new(
        repo: Arc<R>,
        snapshot_repo: Arc<S>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self {
            repo,
            snapshot_repo,
            membership_reader,
            publisher,
        }
    }
}

impl<R, S, M, P> Clone for AppState<R, S, M, P> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
            snapshot_repo: Arc::clone(&self.snapshot_repo),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
