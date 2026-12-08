//! Ports of the Debt Planner context (RPITIT static dispatch).
//!
//! `LoanKindRepository` (Slice B1) and `LoanRepository` (Slice B2) will be added here
//! alongside their aggregate/entity types.

use std::future::Future;

use crate::errors::DomainError;
use crate::shared_kernel::{
    currency_code::CurrencyCode,
    ids::{FamilyId, LoanId},
    money::NonNegativeMoney,
};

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
