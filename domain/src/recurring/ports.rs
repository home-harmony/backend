//! Ports owned by the Recurring Payments context.

use std::future::Future;

use crate::errors::DomainError;
use crate::shared_kernel::{CurrencyCode, FamilyId, LoanId};

/// Loan status as `recurring` sees it for an insurance link (`RC-18`). `recurring`'s own enum,
/// so the context never imports `debt::LoanStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedLoanStatus {
    /// The loan is being repaid.
    Active,
    /// Repayment is paused; the insurance still runs.
    Paused,
    /// The loan is paid off; it can no longer take an insurance link.
    PaidOff,
}

/// The loan passed to `register_at` / `update_at` when `linked_loan_id` is set (`RC-17..21`).
/// Never `domain::debt::Loan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedLoanView {
    /// The loan's id.
    pub loan_id: LoanId,
    /// The family that owns the loan.
    pub family_id: FamilyId,
    /// The loan's currency; the insurance must use the same one.
    pub currency: CurrencyCode,
    /// The loan's status.
    pub status: LinkedLoanStatus,
    /// `true` when the loan is soft-deleted.
    pub is_deleted: bool,
}

/// Read port for the insurance link (ADR-0023 amendment 2026-12-14), implemented in
/// `infrastructure` over `debt_loans`. Real implementation lands in Sprint 6 B2.
pub trait LoanLinkReader: Send + Sync {
    /// The loan `loan_id` of `family_id`, or `None` when no loan has that id in the family.
    fn linked_loan(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> impl Future<Output = Result<Option<LinkedLoanView>, DomainError>> + Send;
}
