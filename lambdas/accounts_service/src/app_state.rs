//! Shared Axum application state for `accounts_service`.

use std::sync::Arc;

/// Dependency container shared across `accounts_service` handlers.
pub struct AppState<R, M, P> {
    pub repo: Arc<R>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
}

impl<R, M, P> AppState<R, M, P> {
    /// Constructs a new [`AppState`] from account repository, membership reader, and event publisher ports.
    #[must_use]
    pub fn new(repo: Arc<R>, membership_reader: Arc<M>, publisher: Arc<P>) -> Self {
        Self {
            repo,
            membership_reader,
            publisher,
        }
    }
}

impl<R, M, P> Clone for AppState<R, M, P> {
    fn clone(&self) -> Self {
        Self {
            repo: Arc::clone(&self.repo),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
        }
    }
}
