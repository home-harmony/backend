//! Errors owned by the Foreign-exchange context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainError::Fx`]; messages and API codes are unchanged.

use thiserror::Error;

use crate::errors::DomainError;

/// Exchange-rate rule violations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FxError {
    #[error("Exchange rate unavailable for currency pairs: {missing_pairs:?}")]
    ExchangeRateUnavailable { missing_pairs: Vec<String> },

    #[error("Invalid exchange rate: {reason}")]
    InvalidExchangeRate { reason: String },
}

impl From<FxError> for DomainError {
    fn from(err: FxError) -> Self {
        Self::Fx(err)
    }
}
