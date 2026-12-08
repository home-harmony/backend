//! Ports of the Debt Planner context (RPITIT static dispatch).

use std::future::Future;

use super::{loan::Loan, loan_kind::LoanKind, value_objects::LoanKindName};
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::shared_kernel::{
    currency_code::CurrencyCode,
    ids::{FamilyId, LoanId, LoanKindId},
    money::NonNegativeMoney,
    ports::Updated,
};

/// Read projection pairing a [`Loan`] aggregate with its joined [`LoanKindName`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoanWithKind {
    pub loan: Loan,
    pub loan_kind_name: LoanKindName,
}

/// Persistence port for the [`Loan`] aggregate root (`debt_loans`).
pub trait LoanRepository: Send + Sync {
    /// Read-only lookup of a [`Loan`] in `family_id` with its joined `LoanKindName`
    /// (includes soft-deleted loans so handlers can surface `410 LOAN_DELETED`).
    fn find_by_id(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> impl Future<Output = Result<Option<LoanWithKind>, DomainError>> + Send;

    /// Lists loans belonging to `family_id`, excluding soft-deleted rows unless `include_deleted`
    /// is `true`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> impl Future<Output = Result<Vec<LoanWithKind>, DomainError>> + Send;

    /// Inserts a newly registered [`Loan`].
    fn insert_new(&self, loan: &Loan) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read -> mutate -> write of one [`Loan`] inside an OCC-retried transaction.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;
}

/// Persistence port for the [`LoanKind`] entity (global system + family custom loan kinds).
pub trait LoanKindRepository: Send + Sync {
    /// Read-only load of a [`LoanKind`] visible to `family_id` (custom row for `family_id` or
    /// global system row where `family_id IS NULL`), including soft-deleted custom rows.
    fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
    ) -> impl Future<Output = Result<Option<LoanKind>, DomainError>> + Send;

    /// Lists global system loan kinds and `family_id`'s custom loan kinds, excluding soft-deleted
    /// rows unless `include_deleted` is `true`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> impl Future<Output = Result<Vec<LoanKind>, DomainError>> + Send;

    /// Inserts a newly created family-scoped custom [`LoanKind`].
    fn insert_new(
        &self,
        loan_kind: &LoanKind,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read -> mutate -> write of one [`LoanKind`] inside an OCC-retried transaction.
    ///
    /// Loads both custom (`family_id = $2`) and system (`family_id IS NULL`) rows so domain
    /// methods surface [`DomainError::CannotModifySystemLoanKind`] (`409`) for system rows
    /// and [`DomainError::LoanKindNotFound`] (`404`) when missing or owned by another family.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut LoanKind) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;
}

/// Consumer-owned read port summing recurring obligations linked to a loan (`ADR-0010`).
///
/// Used to compute `DebtServiceCost(loan) = monthly_payment + sum(linked obligations)`.
/// In Sprint 4 (`Recurring Payments` lands in Sprint 5), [`ZeroLinkedObligationsReader`]
/// returns `0` in the loan's currency.
pub trait LinkedObligationsReader: Send + Sync {
    /// Returns the monthly total of active recurring obligations linked to `loan_id`.
    fn sum_monthly_obligations(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        currency: &CurrencyCode,
    ) -> impl Future<Output = Result<NonNegativeMoney, DomainError>> + Send;
}

/// Sprint 4 stub [`LinkedObligationsReader`] returning `0` until Recurring Payments ships in Sprint 5.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZeroLinkedObligationsReader;

impl LinkedObligationsReader for ZeroLinkedObligationsReader {
    async fn sum_monthly_obligations(
        &self,
        _family_id: FamilyId,
        _loan_id: LoanId,
        currency: &CurrencyCode,
    ) -> Result<NonNegativeMoney, DomainError> {
        Ok(NonNegativeMoney::zero(currency.clone()))
    }
}
