//! Ports shared by every bounded context.

use std::future::Future;

use crate::errors::DomainError;
use crate::events::DomainEvent;

/// Result of a committed atomic aggregate update: the closure's value plus its events.
#[derive(Debug, Clone, PartialEq)]
pub struct Updated<T> {
    pub value: T,
    pub events: Vec<DomainEvent>,
}

/// Outbound port for publishing committed [`DomainEvent`]s to EventBridge (ADR-0017).
pub trait EventPublisher: Send + Sync {
    /// Publishes a batch of domain events after database persistence commits.
    fn publish(
        &self,
        events: &[DomainEvent],
    ) -> impl Future<Output = Result<(), DomainError>> + Send;
}
