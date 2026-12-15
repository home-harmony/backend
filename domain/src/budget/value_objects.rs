//! Value objects of the Budget & Limits context (`BG-*`, ADR-0013).

use serde::{Deserialize, Serialize};

use super::errors::BudgetError;

/// Default envelope alert threshold percentage (`BG-22`).
pub const DEFAULT_ALERT_THRESHOLD_PERCENT: i16 = 80;
/// Lowest valid envelope alert threshold percentage (`BG-22`).
pub const MIN_ALERT_THRESHOLD_PERCENT: i16 = 1;
/// Highest valid envelope alert threshold percentage (`BG-22`).
pub const MAX_ALERT_THRESHOLD_PERCENT: i16 = 100;

/// Lifecycle state of a [`super::MonthlyBudget`] (`ADR-0013`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStatus {
    Draft,
    Active,
}

/// Kind of a [`super::BudgetEnvelope`] (`S6-P0-8`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvelopeKind {
    Committed,
    Discretionary,
}

impl BudgetStatus {
    /// Canonical lowercase wire / DB value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Active => "active",
        }
    }

    /// Parses the wire / DB value.
    pub fn parse(value: &str) -> Result<Self, BudgetError> {
        match value {
            "draft" => Ok(Self::Draft),
            "active" => Ok(Self::Active),
            other => Err(BudgetError::InvalidEnvelope {
                reason: format!("unknown budget status '{other}'"),
            }),
        }
    }
}

impl EnvelopeKind {
    /// Canonical lowercase wire / DB value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Discretionary => "discretionary",
        }
    }

    /// Parses the wire / DB value.
    pub fn parse(value: &str) -> Result<Self, BudgetError> {
        match value {
            "committed" => Ok(Self::Committed),
            "discretionary" => Ok(Self::Discretionary),
            other => Err(BudgetError::InvalidEnvelope {
                reason: format!("unknown envelope kind '{other}'"),
            }),
        }
    }
}
