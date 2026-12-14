//! Errors owned by the Recurring Payments context (`S6-P0-4`, `RC-*` vocabulary).
//!
//! Wrapped by the crate-root [`DomainError::Recurring`]. The insurance-link errors carry the Debt
//! wire codes (`LOAN_NOT_FOUND`, `LOAN_DELETED`, `LOAN_NOT_ACTIVE`, `CURRENCY_MISMATCH`) without
//! using a Debt variant, because `recurring` does not import `debt`.

use chrono::NaiveDate;
use thiserror::Error;

use super::ports::LinkedLoanStatus;
use super::value_objects::{RecurringKind, RecurringNameError};
use crate::errors::DomainError;
use crate::shared_kernel::{CurrencyCode, LoanId, RecurringPaymentId, RecurringPaymentRecordId};

/// Recurring payment, schedule, record and insurance-link rule violations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecurringError {
    #[error("Invalid recurring payment name: {reason}")]
    InvalidRecurringName { reason: String },

    #[error("Invalid recurring payment notes: {reason}")]
    InvalidRecurringNotes { reason: String },

    #[error("Invalid recurring payment schedule: {reason}")]
    InvalidRecurringSchedule { reason: String },

    #[error("Only an insurance item can be linked to a loan (kind: {})", kind.as_str())]
    InsuranceLinkNotAllowed { kind: RecurringKind },

    #[error("Recurring payment not found: {recurring_payment_id}")]
    RecurringPaymentNotFound {
        recurring_payment_id: RecurringPaymentId,
    },

    /// Deleted is "not found" on every route (`RC-13`, `RC-25`).
    #[error("Recurring payment has been deleted: {recurring_payment_id}")]
    RecurringPaymentDeleted {
        recurring_payment_id: RecurringPaymentId,
    },

    #[error("Recurring payment is inactive: {recurring_payment_id}")]
    RecurringPaymentInactive {
        recurring_payment_id: RecurringPaymentId,
    },

    #[error("Recurring payment record {record_id} is not the latest non-reversed record")]
    RecordNotReversible { record_id: RecurringPaymentRecordId },

    #[error("Invalid payment date {paid_date}: must be between {earliest} and {latest}")]
    InvalidPaymentDate {
        paid_date: NaiveDate,
        earliest: NaiveDate,
        latest: NaiveDate,
    },

    // ── Insurance link (ADR-0010, slice B2) ─────────────────────────────────────
    #[error("Loan not found: {loan_id}")]
    LinkedLoanNotFound { loan_id: LoanId },

    #[error("Loan has been deleted: {loan_id}")]
    LinkedLoanDeleted { loan_id: LoanId },

    #[error("Loan {loan_id} is not active ({status:?})")]
    LinkedLoanNotActive {
        loan_id: LoanId,
        status: LinkedLoanStatus,
    },

    #[error("Currency mismatch with loan {loan_id}: expected {expected}, got {actual}")]
    LinkedLoanCurrencyMismatch {
        loan_id: LoanId,
        expected: CurrencyCode,
        actual: CurrencyCode,
    },
}

impl From<RecurringError> for DomainError {
    fn from(err: RecurringError) -> Self {
        Self::Recurring(err)
    }
}

impl From<RecurringNameError> for DomainError {
    fn from(err: RecurringNameError) -> Self {
        RecurringError::InvalidRecurringName {
            reason: err.to_string(),
        }
        .into()
    }
}
