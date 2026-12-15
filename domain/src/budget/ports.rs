//! Persistence and read ports of the Budget & Limits context (RPITIT static dispatch).

use std::future::Future;

use chrono::NaiveDate;

use super::monthly_budget::MonthlyBudget;
use crate::{
    debt::LoanStatus,
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{CategoryId, FamilyId, LoanId, PositiveMoney, Updated, YearMonth},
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

/// Kind of non-reversed ledger row included in monthly budget spending (`BG-09`, `BG-10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpendingEntryKind {
    /// `ledger_transactions.kind = 'expense'` (matched to envelopes by `category_id`).
    Expense,
    /// `ledger_transactions.kind = 'loan_payment'` (accumulated into `loan_payments.spent`).
    LoanPayment,
}

/// Read-only ledger row projection needed to evaluate monthly budget `spent` (`BG-09..11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlySpendingEntry {
    pub kind: SpendingEntryKind,
    pub category_id: Option<CategoryId>,
    pub amount: PositiveMoney,
    /// UTC calendar date of `occurred_at`, used for `FX-04` dated conversion (`BG-10`).
    pub occurred_date: NaiveDate,
}

/// Consumer-owned read port loading non-reversed monthly `expense` and `loan_payment` rows.
pub trait MonthlySpendingReader: Send + Sync {
    /// Returns active, un-amended `expense` and `loan_payment` rows for `family_id` whose
    /// `occurred_at` falls in `year_month` (UTC).
    fn list_monthly_spending(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
    ) -> impl Future<Output = Result<Vec<MonthlySpendingEntry>, DomainError>> + Send;
}

/// Minimal loan commitment snapshot needed by budget reads and TDS calculation (`BG-09`, `BG-14`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetLoanCommitment {
    pub loan_id: LoanId,
    pub family_id: FamilyId,
    pub status: LoanStatus,
    pub is_deleted: bool,
    pub monthly_payment: PositiveMoney,
}

/// Consumer-owned read port loading a family's loans for budget evaluation (`BG-09`, `BG-14`).
pub trait BudgetLoanReader: Send + Sync {
    /// Returns the loans of `family_id` needed for budget evaluation (`Active` and `Paused`
    /// non-deleted loans; callers filter defensively in domain code too).
    fn list_loans_for_budget(
        &self,
        family_id: FamilyId,
    ) -> impl Future<Output = Result<Vec<BudgetLoanCommitment>, DomainError>> + Send;
}
