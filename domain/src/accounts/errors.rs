//! Errors owned by the Payment Accounts context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainError::Accounts`]; messages and API codes are unchanged.
//! `AccountNotFound` / `AccountDeleted` stay on the root: other contexts raise them too.

use thiserror::Error;

use crate::accounts::value_objects::{
    AccountKind,
    account_fields::{AccountNameError, BankNameError, LastFourError},
};
use crate::errors::DomainError;
use crate::shared_kernel::YearMonth;

/// Payment-account and snapshot rule violations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AccountsError {
    #[error("Invalid account name: {reason}")]
    InvalidAccountName { reason: String },

    #[error("Invalid bank name: {reason}")]
    InvalidBankName { reason: String },

    #[error("Invalid last four digits: {reason}")]
    InvalidLastFour { reason: String },

    #[error("Credit limit is only allowed for credit card accounts, not '{kind}'")]
    CreditLimitNotAllowed { kind: AccountKind },

    /// A snapshot was requested for a month that has not ended plus `WATERMARK_LAG` (`AC-19`).
    #[error("Month {year_month} has not closed yet")]
    MonthNotClosed { year_month: YearMonth },
}

impl From<AccountsError> for DomainError {
    fn from(err: AccountsError) -> Self {
        Self::Accounts(err)
    }
}

macro_rules! reason_from {
    ($source:ty => $variant:ident) => {
        impl From<$source> for DomainError {
            fn from(err: $source) -> Self {
                AccountsError::$variant {
                    reason: err.to_string(),
                }
                .into()
            }
        }
    };
}

reason_from!(AccountNameError => InvalidAccountName);
reason_from!(BankNameError => InvalidBankName);
reason_from!(LastFourError => InvalidLastFour);
