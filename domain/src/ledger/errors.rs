//! Errors owned by the Ledger context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainError::Ledger`]; messages and API codes are unchanged.
//! `CategoryNotFound` / `CategoryDeleted` / `CategoryKindMismatch` / `SameAccountTransfer` stay
//! on the root: other contexts raise them too.

use thiserror::Error;

use crate::errors::DomainError;
use crate::ledger::value_objects::ledger_fields::{
    CategoryIconError, CategoryNameError, TagError, TransactionDescriptionError,
};
use crate::shared_kernel::{CategoryId, TransactionId};

/// Category and transaction rule violations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LedgerError {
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

    #[error("Cannot modify or delete system category: {category_id}")]
    CannotModifySystemCategory { category_id: CategoryId },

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

    /// Rows written for a recurring record or a goal contribution change only through their
    /// source's reverse (`LD-49`).
    #[error("Cannot amend or delete a transaction created from a recurring payment or goal")]
    CannotMutateSourcedTransaction,

    #[error("Cash withdrawal must move from a non-cash account to a cash account")]
    InvalidCashWithdrawalAccounts,

    #[error("Cross-currency transfer requires destination_amount")]
    CrossCurrencyDestinationRequired,

    #[error("Same-currency transfer must not specify destination_amount")]
    SameCurrencyDestinationForbidden,
}

impl From<LedgerError> for DomainError {
    fn from(err: LedgerError) -> Self {
        Self::Ledger(err)
    }
}

macro_rules! reason_from {
    ($source:ty => $variant:ident) => {
        impl From<$source> for DomainError {
            fn from(err: $source) -> Self {
                LedgerError::$variant {
                    reason: err.to_string(),
                }
                .into()
            }
        }
    };
}

reason_from!(CategoryNameError => InvalidCategoryName);
reason_from!(CategoryIconError => InvalidCategoryIcon);
reason_from!(TagError => InvalidTag);
reason_from!(TransactionDescriptionError => InvalidDescription);
