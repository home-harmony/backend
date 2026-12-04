//! `AccountKind` — classification of a payment-account instrument.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::errors::DomainError;

/// Classification of a [`PaymentAccount`](crate::accounts::PaymentAccount) instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    CreditCard,
    DebitCard,
    Cash,
    BankAccount,
}

impl AccountKind {
    /// Returns the canonical snake_case persistence/wire identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreditCard => "credit_card",
            Self::DebitCard => "debit_card",
            Self::Cash => "cash",
            Self::BankAccount => "bank_account",
        }
    }
}

impl fmt::Display for AccountKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<&str> for AccountKind {
    type Error = DomainError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "credit_card" => Ok(Self::CreditCard),
            "debit_card" => Ok(Self::DebitCard),
            "cash" => Ok(Self::Cash),
            "bank_account" => Ok(Self::BankAccount),
            _ => Err(DomainError::InvariantViolation {
                message: "Unknown account kind".to_owned(),
            }),
        }
    }
}

impl TryFrom<String> for AccountKind {
    type Error = DomainError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.as_str())
    }
}
