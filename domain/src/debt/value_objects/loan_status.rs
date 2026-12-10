//! Lifecycle status of a [`Loan`](crate::debt) (`Active`, `Paused`, `PaidOff`).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::errors::DomainError;

/// Lifecycle state of a registered loan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoanStatus {
    Active,
    Paused,
    PaidOff,
}

impl LoanStatus {
    /// Returns the canonical lowercase persistence/wire string representation.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::PaidOff => "paid_off",
        }
    }
}

impl fmt::Display for LoanStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl TryFrom<&str> for LoanStatus {
    type Error = DomainError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "paid_off" => Ok(Self::PaidOff),
            _ => Err(DomainError::InvariantViolation {
                message: format!("Unknown loan status '{value}'"),
            }),
        }
    }
}

impl TryFrom<String> for LoanStatus {
    type Error = DomainError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loan_status_serializes_and_parses_snake_case() {
        for (status, wire) in [
            (LoanStatus::Active, "active"),
            (LoanStatus::Paused, "paused"),
            (LoanStatus::PaidOff, "paid_off"),
        ] {
            assert_eq!(status.as_str(), wire);
            assert_eq!(LoanStatus::try_from(wire).unwrap(), status);
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{wire}\"")
            );
        }
        assert!(LoanStatus::try_from("closed").is_err());
    }
}
