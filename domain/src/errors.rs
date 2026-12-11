//! Domain errors — strongly-typed error variants for all domain invariant violations.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use thiserror::Error;
use uuid::Uuid;

use crate::accounts::value_objects::{
    AccountKind,
    account_fields::{AccountNameError, BankNameError, LastFourError},
};
use crate::debt::value_objects::{
    LoanStatus,
    loan_fields::{LenderNameError, LoanKindNameError, LoanNameError},
};
use crate::family::value_objects::{
    email::EmailError, family_name::FamilyNameError, invite_ttl::InviteTtlError,
    member_display_name::MemberDisplayNameError, relationship::RelationshipError,
};
use crate::ledger::value_objects::ledger_fields::{
    CategoryIconError, CategoryNameError, TagError, TransactionDescriptionError,
};
use crate::shared_kernel::{
    CurrencyCode, Role, YearMonth,
    currency_code::CurrencyCodeError,
    hex_color::HexColorError,
    ids::{
        AccountId, CategoryId, FamilyId, LoanId, LoanKindId, LoanPaymentId, MemberId,
        TransactionId, UserId,
    },
};

/// Errors that can occur within the domain layer.
/// These are pure business-rule violations, not I/O or infrastructure errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DomainError {
    // ── Money / Currency ──────────────────────────────────────────────────────────
    #[error("Cannot mix currencies: expected {expected}, got {actual}")]
    CurrencyMismatch {
        expected: CurrencyCode,
        actual: CurrencyCode,
    },

    #[error("Amount must be strictly positive: {amount}")]
    NonPositiveAmount { amount: Decimal },

    #[error("Amount cannot be negative: {amount}")]
    NegativeAmount { amount: Decimal },

    #[error("Arithmetic overflow during {operation}")]
    ArithmeticOverflow { operation: &'static str },

    #[error("Invalid currency code: {reason}")]
    InvalidCurrencyCode { reason: String },

    #[error("Invalid year-month: {reason}")]
    InvalidYearMonth { reason: String },

    #[error("Invalid hex color: {reason}")]
    InvalidHexColor { reason: String },

    // ── Family ───────────────────────────────────────────────────────────────────
    #[error("Invalid family name: {reason}")]
    InvalidFamilyName { reason: String },

    #[error("Invalid display name: {reason}")]
    InvalidDisplayName { reason: String },

    #[error("Invalid email: {reason}")]
    InvalidEmail { reason: String },

    #[error("Invalid relationship: {reason}")]
    InvalidRelationship { reason: String },

    #[error("Invalid invite TTL: {reason}")]
    InvalidInviteTtl { reason: String },

    #[error("Family not found: {family_id}")]
    FamilyNotFound { family_id: FamilyId },

    #[error("Family has been deleted")]
    FamilyDeleted,

    #[error("Family already has an owner and cannot have a second one")]
    DuplicateOwner,

    #[error("User is already an active member of this family: {user_id}")]
    MemberAlreadyExists { user_id: UserId },

    #[error("Member not found in family: {member_id}")]
    MemberNotFound { member_id: MemberId },

    #[error("User is not an active member of this family: {user_id}")]
    UserNotInFamily { user_id: UserId },

    #[error("Cannot remove the family owner")]
    CannotRemoveOwner,

    // ── Invite tokens ────────────────────────────────────────────────────────────
    #[error("Invite token not found")]
    InviteTokenNotFound,

    #[error("Invite token has expired")]
    TokenExpired,

    #[error("Invite token has already been used")]
    TokenAlreadyUsed,

    // ── Payment Accounts ─────────────────────────────────────────────────────────
    #[error("Invalid account name: {reason}")]
    InvalidAccountName { reason: String },

    #[error("Invalid bank name: {reason}")]
    InvalidBankName { reason: String },

    #[error("Invalid last four digits: {reason}")]
    InvalidLastFour { reason: String },

    #[error("Payment account not found: {account_id}")]
    AccountNotFound { account_id: AccountId },

    #[error("Payment account has been deleted: {account_id}")]
    AccountDeleted { account_id: AccountId },

    #[error("Credit limit is only allowed for credit card accounts, not '{kind}'")]
    CreditLimitNotAllowed { kind: AccountKind },

    /// A snapshot was requested for a month that has not ended plus `WATERMARK_LAG` (`AC-19`).
    #[error("Month {year_month} has not closed yet")]
    MonthNotClosed { year_month: YearMonth },

    // ── Ledger & Categories ──────────────────────────────────────────────────────
    #[error("Invalid category name: {reason}")]
    InvalidCategoryName { reason: String },

    #[error("Invalid category icon: {reason}")]
    InvalidCategoryIcon { reason: String },

    #[error("Invalid tag: {reason}")]
    InvalidTag { reason: String },

    #[error("Too many tags (maximum {max})")]
    TooManyTags { max: usize },

    #[error("Invalid transaction description: {reason}")]
    InvalidDescription { reason: String },

    #[error("Category not found: {category_id}")]
    CategoryNotFound { category_id: CategoryId },

    #[error("Category has been deleted: {category_id}")]
    CategoryDeleted { category_id: CategoryId },

    #[error("Cannot modify or delete system category: {category_id}")]
    CannotModifySystemCategory { category_id: CategoryId },

    #[error("Category kind mismatch: expected {expected}, got {actual}")]
    CategoryKindMismatch { expected: String, actual: String },

    #[error("Transaction not found: {transaction_id}")]
    TransactionNotFound { transaction_id: TransactionId },

    #[error("Transaction has been deleted: {transaction_id}")]
    TransactionDeleted { transaction_id: TransactionId },

    #[error("Transaction has already been amended: {transaction_id}")]
    TransactionAlreadyAmended { transaction_id: TransactionId },

    #[error("Cannot amend or delete a reversal transaction")]
    CannotAmendReversal,

    /// Loan payments are owned by the Debt & Loans context and change only through it (`LD-27`).
    #[error("Cannot amend or delete a loan payment transaction")]
    CannotMutateLoanPayment,

    #[error("Source and destination accounts must be distinct: {account_id}")]
    SameAccountTransfer { account_id: AccountId },

    #[error("Cash withdrawal must move from a non-cash account to a cash account")]
    InvalidCashWithdrawalAccounts,

    #[error("Cross-currency transfer requires destination_amount")]
    CrossCurrencyDestinationRequired,

    #[error("Same-currency transfer must not specify destination_amount")]
    SameCurrencyDestinationForbidden,

    #[error("Idempotency key already used with a different payload: {idempotency_key}")]
    IdempotencyConflict { idempotency_key: Uuid },

    // ── Debt & Loans (ADR-0007, ADR-0008, ADR-0009) ──────────────────────────────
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

    #[error("The payer account is in the loan's currency; source_amount must be omitted")]
    SameCurrencySourceAmountForbidden,

    #[error("No stored repayment plan for strategy {strategy}")]
    PlanNotFound {
        strategy: crate::debt::repayment::Strategy,
    },

    #[error("Exchange rate unavailable for currency pairs: {missing_pairs:?}")]
    ExchangeRateUnavailable { missing_pairs: Vec<String> },

    #[error("Invalid exchange rate: {reason}")]
    InvalidExchangeRate { reason: String },

    // ── Authorization ────────────────────────────────────────────────────────────
    #[error("Role '{role}' is not permitted to perform this action")]
    InsufficientRole { role: Role },

    // ── Generic ──────────────────────────────────────────────────────────────────
    #[error("Invariant violation: {message}")]
    InvariantViolation { message: String },

    // ── Infrastructure / Port I/O ────────────────────────────────────────────────
    #[error("Internal error: {message}")]
    Internal { message: String },
}

impl From<CurrencyCodeError> for DomainError {
    fn from(err: CurrencyCodeError) -> Self {
        Self::InvalidCurrencyCode {
            reason: err.to_string(),
        }
    }
}

impl From<FamilyNameError> for DomainError {
    fn from(err: FamilyNameError) -> Self {
        Self::InvalidFamilyName {
            reason: err.to_string(),
        }
    }
}

impl From<MemberDisplayNameError> for DomainError {
    fn from(err: MemberDisplayNameError) -> Self {
        Self::InvalidDisplayName {
            reason: err.to_string(),
        }
    }
}

impl From<EmailError> for DomainError {
    fn from(err: EmailError) -> Self {
        Self::InvalidEmail {
            reason: err.to_string(),
        }
    }
}

impl From<RelationshipError> for DomainError {
    fn from(err: RelationshipError) -> Self {
        Self::InvalidRelationship {
            reason: err.to_string(),
        }
    }
}

impl From<InviteTtlError> for DomainError {
    fn from(err: InviteTtlError) -> Self {
        Self::InvalidInviteTtl {
            reason: err.to_string(),
        }
    }
}

impl From<AccountNameError> for DomainError {
    fn from(err: AccountNameError) -> Self {
        Self::InvalidAccountName {
            reason: err.to_string(),
        }
    }
}

impl From<BankNameError> for DomainError {
    fn from(err: BankNameError) -> Self {
        Self::InvalidBankName {
            reason: err.to_string(),
        }
    }
}

impl From<LastFourError> for DomainError {
    fn from(err: LastFourError) -> Self {
        Self::InvalidLastFour {
            reason: err.to_string(),
        }
    }
}

impl From<HexColorError> for DomainError {
    fn from(err: HexColorError) -> Self {
        Self::InvalidHexColor {
            reason: err.to_string(),
        }
    }
}

impl From<CategoryNameError> for DomainError {
    fn from(err: CategoryNameError) -> Self {
        Self::InvalidCategoryName {
            reason: err.to_string(),
        }
    }
}

impl From<CategoryIconError> for DomainError {
    fn from(err: CategoryIconError) -> Self {
        Self::InvalidCategoryIcon {
            reason: err.to_string(),
        }
    }
}

impl From<TagError> for DomainError {
    fn from(err: TagError) -> Self {
        Self::InvalidTag {
            reason: err.to_string(),
        }
    }
}

impl From<TransactionDescriptionError> for DomainError {
    fn from(err: TransactionDescriptionError) -> Self {
        Self::InvalidDescription {
            reason: err.to_string(),
        }
    }
}

impl From<LoanNameError> for DomainError {
    fn from(err: LoanNameError) -> Self {
        Self::InvalidLoanName {
            reason: err.to_string(),
        }
    }
}

impl From<LenderNameError> for DomainError {
    fn from(err: LenderNameError) -> Self {
        Self::InvalidLenderName {
            reason: err.to_string(),
        }
    }
}

impl From<LoanKindNameError> for DomainError {
    fn from(err: LoanKindNameError) -> Self {
        Self::InvalidLoanKindName {
            reason: err.to_string(),
        }
    }
}
