//! Errors owned by the Debt & Loans context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainError::Debt`]; messages and API codes are unchanged.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::debt::repayment::{
    PlanResult, RepaymentError, RepaymentPlanCalculator, RepaymentPlanInput, Strategy,
    monthly_interest,
};
use crate::debt::value_objects::{
    LoanStatus,
    loan_fields::{LenderNameError, LoanKindNameError, LoanNameError},
};
use crate::errors::DomainError;
use crate::shared_kernel::{AccountId, LoanId, LoanKindId, LoanPaymentId};

/// Loan, loan-kind, payment, linking and plan rule violations (ADR-0007, -0008, -0009, -0014).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DebtError {
    #[error("Invalid loan name: {reason}")]
    InvalidLoanName { reason: String },

    #[error("Invalid lender name: {reason}")]
    InvalidLenderName { reason: String },

    #[error("Invalid loan kind name: {reason}")]
    InvalidLoanKindName { reason: String },

    #[error("Invalid annual interest rate: {reason}")]
    InvalidInterestRate { reason: String },

    #[error("Loan kind not found: {loan_kind_id}")]
    LoanKindNotFound { loan_kind_id: LoanKindId },

    #[error("Loan kind has been deleted: {loan_kind_id}")]
    LoanKindDeleted { loan_kind_id: LoanKindId },

    #[error("Cannot modify or delete system loan kind: {loan_kind_id}")]
    CannotModifySystemLoanKind { loan_kind_id: LoanKindId },

    #[error("Loan not found: {loan_id}")]
    LoanNotFound { loan_id: LoanId },

    #[error("Loan has been deleted: {loan_id}")]
    LoanDeleted { loan_id: LoanId },

    #[error("Loan payment not found: {payment_id}")]
    LoanPaymentNotFound { payment_id: LoanPaymentId },

    #[error("Loan {loan_id} is not active (current status: {status})")]
    LoanNotActive { loan_id: LoanId, status: LoanStatus },

    #[error("Invalid loan status transition from '{from}' to '{to}'")]
    InvalidStatusTransition { from: LoanStatus, to: LoanStatus },

    #[error("Loan principal portion ({principal}) exceeds current balance ({balance})")]
    LoanOverpayment {
        principal: Decimal,
        balance: Decimal,
    },

    #[error(
        "Invalid payment split: principal ({principal}) + interest ({interest}) != total payment ({total})"
    )]
    InvalidPaymentSplit {
        principal: Decimal,
        interest: Decimal,
        total: Decimal,
    },

    #[error("Only the latest non-reversed payment can be reversed (requested: {payment_id})")]
    PaymentNotLatest { payment_id: LoanPaymentId },

    #[error("Loan payment has already been reversed: {payment_id}")]
    PaymentAlreadyReversed { payment_id: LoanPaymentId },

    #[error(
        "Invalid payment due day {payment_due_day} for next payment date {next_payment_date}: \
         expected 1..=31 and next_payment_date.day() == min(payment_due_day, last day of month)"
    )]
    InvalidPaymentDueDay {
        payment_due_day: u8,
        next_payment_date: NaiveDate,
    },

    #[error("Invalid payment date {paid_date}: must be between {earliest} and {latest}")]
    InvalidPaymentDate {
        paid_date: NaiveDate,
        earliest: NaiveDate,
        latest: NaiveDate,
    },

    // ── Credit-card linking (ADR-0014 revision 2026-12-10) ───────────────────────
    #[error("Account {account_id} is not a credit card and cannot be linked to a loan")]
    AccountNotCreditCard { account_id: AccountId },

    #[error(
        "Loan kind {loan_kind_id} cannot be linked to an account (only the system credit_card kind)"
    )]
    LoanKindNotLinkable { loan_kind_id: LoanKindId },

    #[error("Loan {loan_id} is already linked to an account")]
    LoanAlreadyLinked { loan_id: LoanId },

    #[error("Account {account_id} is already linked to another loan")]
    AccountAlreadyLinked { account_id: AccountId },

    #[error("The loan kind of linked loan {loan_id} cannot change while it is linked")]
    LinkedLoanKindLocked { loan_id: LoanId },

    #[error("The balance of linked loan {loan_id} is derived from its card and cannot be set")]
    LinkedLoanBalanceDerived { loan_id: LoanId },

    #[error("The payer account {account_id} is the card linked to this loan")]
    PayerIsLinkedAccount { account_id: AccountId },

    #[error(
        "Payment {payment_id} was recorded while the loan was linked and cannot be reversed after unlink"
    )]
    LinkedPaymentNotReversible { payment_id: LoanPaymentId },

    #[error("Loan {loan_id} is not linked to an account")]
    LoanNotLinked { loan_id: LoanId },

    #[error("The payer account is in another currency than the loan; source_amount is required")]
    CrossCurrencySourceAmountRequired,

    #[error("No stored repayment plan for strategy {strategy}")]
    PlanNotFound { strategy: Strategy },

    #[error("Extra monthly budget is required when no current-month budget TDS is available")]
    ExtraBudgetRequired { missing_pairs: Vec<String> },
}

impl From<DebtError> for DomainError {
    fn from(err: DebtError) -> Self {
        Self::Debt(err)
    }
}

/// The engine's errors keep their API codes: money errors are the shared root variants,
/// `InvalidInterestRate` is the Debt one.
impl From<RepaymentError> for DomainError {
    fn from(err: RepaymentError) -> Self {
        match err {
            RepaymentError::CurrencyMismatch { expected, actual } => {
                Self::CurrencyMismatch { expected, actual }
            }
            RepaymentError::NonPositiveAmount { amount } => Self::NonPositiveAmount { amount },
            RepaymentError::NegativeAmount { amount } => Self::NegativeAmount { amount },
            RepaymentError::ArithmeticOverflow { operation } => {
                Self::ArithmeticOverflow { operation }
            }
            RepaymentError::InvalidInterestRate { reason } => {
                DebtError::InvalidInterestRate { reason }.into()
            }
            RepaymentError::InvariantViolation { message } => Self::InvariantViolation { message },
        }
    }
}

/// Lets the engine use `?` on `shared_kernel` money constructors, which return the crate error.
/// Only money errors can come from there; anything else is an engine invariant breach.
impl From<DomainError> for RepaymentError {
    fn from(err: DomainError) -> Self {
        match err {
            DomainError::CurrencyMismatch { expected, actual } => {
                Self::CurrencyMismatch { expected, actual }
            }
            DomainError::NonPositiveAmount { amount } => Self::NonPositiveAmount { amount },
            DomainError::NegativeAmount { amount } => Self::NegativeAmount { amount },
            DomainError::ArithmeticOverflow { operation } => Self::ArithmeticOverflow { operation },
            other => Self::InvariantViolation {
                message: other.to_string(),
            },
        }
    }
}

impl RepaymentPlanCalculator {
    /// Simulates the requested strategy alongside a minimum-only baseline (`LN-32`..`LN-43`);
    /// [`RepaymentPlanCalculator::run`] with the crate error.
    pub fn simulate(input: &RepaymentPlanInput) -> Result<PlanResult, DomainError> {
        Self::run(input).map_err(DomainError::from)
    }
}

/// Exact monthly interest with Banker's rounding (`LN-32`); [`monthly_interest`] with the crate
/// error.
pub fn compute_monthly_interest(
    balance: Decimal,
    annual_rate_fraction: Decimal,
) -> Result<Decimal, DomainError> {
    monthly_interest(balance, annual_rate_fraction).map_err(DomainError::from)
}

macro_rules! reason_from {
    ($source:ty => $variant:ident) => {
        impl From<$source> for DomainError {
            fn from(err: $source) -> Self {
                DebtError::$variant {
                    reason: err.to_string(),
                }
                .into()
            }
        }
    };
}

reason_from!(LoanNameError => InvalidLoanName);
reason_from!(LenderNameError => InvalidLenderName);
reason_from!(LoanKindNameError => InvalidLoanKindName);
