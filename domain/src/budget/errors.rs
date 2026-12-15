//! Errors owned by the Budget & Limits context (`S6-P0-4`, `BG-*`).

use thiserror::Error;

use crate::errors::DomainError;
use crate::shared_kernel::{BudgetId, CategoryId, YearMonth};

/// Validation and lifecycle errors of a monthly budget (`BG-*`).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BudgetError {
    #[error("Budget not found for {year_month}")]
    BudgetNotFound { year_month: YearMonth },

    #[error("Budget {budget_id} for {year_month} is already active")]
    BudgetAlreadyActive {
        budget_id: BudgetId,
        year_month: YearMonth,
    },

    #[error("Duplicate envelope category {category_id} in budget")]
    DuplicateEnvelopeCategory { category_id: CategoryId },

    #[error("Invalid budget envelope: {reason}")]
    InvalidEnvelope { reason: String },

    #[error("Exchange rate unavailable for: {}", missing_pairs.join(", "))]
    ExchangeRateUnavailable { missing_pairs: Vec<String> },
}

impl From<BudgetError> for DomainError {
    fn from(err: BudgetError) -> Self {
        Self::Budget(err)
    }
}
