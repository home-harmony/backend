//! Domain errors — strongly-typed error variants for all domain invariant violations.
//!
//! Each bounded context owns its error enum (`family::errors::FamilyError`, …); the root
//! [`DomainError`] wraps them, one variant per context, and keeps the variants several contexts
//! raise (ADR-0023 amendment 2026-12-14, `S6-P0-4` A). Messages and API codes are unchanged by the
//! split. This module imports context modules only for the wrapper variants.

use rust_decimal::Decimal;
use thiserror::Error;
use uuid::Uuid;

use crate::accounts::errors::AccountsError;
use crate::budget::errors::BudgetError;
use crate::debt::errors::DebtError;
use crate::family::errors::FamilyError;
use crate::fx::errors::FxError;
use crate::ledger::errors::LedgerError;
use crate::planning::errors::PlanningError;
use crate::recurring::errors::RecurringError;
use crate::shared_kernel::{
    CurrencyCode, Role,
    currency_code::CurrencyCodeError,
    hex_color::HexColorError,
    ids::{AccountId, CategoryId},
};

/// Errors that can occur within the domain layer.
/// These are pure business-rule violations, not I/O or infrastructure errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DomainError {
    // ── Contexts ─────────────────────────────────────────────────────────────────
    #[error(transparent)]
    Family(FamilyError),

    #[error(transparent)]
    Accounts(AccountsError),

    #[error(transparent)]
    Ledger(LedgerError),

    #[error(transparent)]
    Debt(DebtError),

    #[error(transparent)]
    Fx(FxError),

    #[error(transparent)]
    Recurring(RecurringError),

    #[error(transparent)]
    Budget(BudgetError),

    #[error(transparent)]
    Planning(PlanningError),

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

    // ── Shared by several contexts ───────────────────────────────────────────────
    #[error("Payment account not found: {account_id}")]
    AccountNotFound { account_id: AccountId },

    #[error("Payment account has been deleted: {account_id}")]
    AccountDeleted { account_id: AccountId },

    #[error("Category not found: {category_id}")]
    CategoryNotFound { category_id: CategoryId },

    #[error("Category has been deleted: {category_id}")]
    CategoryDeleted { category_id: CategoryId },

    #[error("Category kind mismatch: expected {expected}, got {actual}")]
    CategoryKindMismatch { expected: String, actual: String },

    #[error("Source and destination accounts must be distinct: {account_id}")]
    SameAccountTransfer { account_id: AccountId },

    #[error("The payer account is in the loan's currency; source_amount must be omitted")]
    SameCurrencySourceAmountForbidden,

    #[error("Idempotency key already used with a different payload: {idempotency_key}")]
    IdempotencyConflict { idempotency_key: Uuid },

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

impl From<HexColorError> for DomainError {
    fn from(err: HexColorError) -> Self {
        Self::InvalidHexColor {
            reason: err.to_string(),
        }
    }
}
