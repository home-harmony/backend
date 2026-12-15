//! Persistence ports of the Budget & Limits context (RPITIT static dispatch).

use std::future::Future;

use super::monthly_budget::MonthlyBudget;
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{FamilyId, Updated, YearMonth},
};

/// Outcome of an idempotent [`BudgetRepository::create_if_absent`] call (`BG-04`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateDraftOutcome {
    /// A brand-new draft was inserted (`201 Created`).
    Created(MonthlyBudget),
    /// A budget for `(family_id, year_month)` already existed (`200 OK`, no event).
    Existing(MonthlyBudget),
}

/// Persistence port for [`MonthlyBudget`] and its [`super::BudgetEnvelope`]s.
pub trait BudgetRepository: Send + Sync {
    /// Read-only lookup of `family_id`'s budget for `year_month`, with all its envelopes.
    fn find_by_month(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
    ) -> impl Future<Output = Result<Option<MonthlyBudget>, DomainError>> + Send;

    /// Idempotently inserts `budget` if `(family_id, year_month)` has no budget yet, otherwise
    /// returns the existing budget unchanged (`BG-04`).
    fn create_if_absent(
        &self,
        budget: &MonthlyBudget,
    ) -> impl Future<Output = Result<CreateDraftOutcome, DomainError>> + Send;

    /// Atomically locks the budget row for `(family_id, year_month)` (`FOR UPDATE`), loads its
    /// envelopes, applies `op(&mut budget)`, and persists any header/envelope updates inside an
    /// OCC-retried transaction. Returns [`super::BudgetError::BudgetNotFound`] when absent.
    fn update_budget<F>(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
        op: F,
    ) -> impl Future<Output = Result<Updated<MonthlyBudget>, DomainError>> + Send
    where
        F: Fn(&mut MonthlyBudget) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync;
}
