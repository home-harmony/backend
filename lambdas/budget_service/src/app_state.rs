//! Shared Axum application state for `budget_service`.

use std::sync::Arc;

use chrono::{DateTime, Utc};

/// Clock provider injected into [`AppState`] so tests can control UTC timestamps deterministically.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Dependency container shared across `budget_service` handlers.
pub struct AppState<B, R, C, E, M, P> {
    pub budget_repo: Arc<B>,
    pub recurring_repo: Arc<R>,
    pub category_repo: Arc<C>,
    pub rate_reader: Arc<E>,
    pub membership_reader: Arc<M>,
    pub publisher: Arc<P>,
    clock: Clock,
}

impl<B, R, C, E, M, P> AppState<B, R, C, E, M, P> {
    /// Constructs a new [`AppState`] using the live UTC clock.
    #[must_use]
    pub fn new(
        budget_repo: Arc<B>,
        recurring_repo: Arc<R>,
        category_repo: Arc<C>,
        rate_reader: Arc<E>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
    ) -> Self {
        Self::with_clock(
            budget_repo,
            recurring_repo,
            category_repo,
            rate_reader,
            membership_reader,
            publisher,
            Arc::new(Utc::now),
        )
    }

    /// Constructs a new [`AppState`] with a custom `clock` (used in tests).
    #[must_use]
    pub fn with_clock(
        budget_repo: Arc<B>,
        recurring_repo: Arc<R>,
        category_repo: Arc<C>,
        rate_reader: Arc<E>,
        membership_reader: Arc<M>,
        publisher: Arc<P>,
        clock: Clock,
    ) -> Self {
        Self {
            budget_repo,
            recurring_repo,
            category_repo,
            rate_reader,
            membership_reader,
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

impl<B, R, C, E, M, P> Clone for AppState<B, R, C, E, M, P> {
    fn clone(&self) -> Self {
        Self {
            budget_repo: Arc::clone(&self.budget_repo),
            recurring_repo: Arc::clone(&self.recurring_repo),
            category_repo: Arc::clone(&self.category_repo),
            rate_reader: Arc::clone(&self.rate_reader),
            membership_reader: Arc::clone(&self.membership_reader),
            publisher: Arc::clone(&self.publisher),
            clock: Arc::clone(&self.clock),
        }
    }
}
