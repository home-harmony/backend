//! `PositiveMoney` — strictly positive (`> 0`) currency-tagged monetary amount.
//!
//! Enforced on every ledger transaction leg (`amount` and `destination_amount`)
//! to prevent zero-value ledger noise and division-by-zero in implied FX rates,
//! and on `PaymentAccount.credit_limit` (absence of a limit is `None`, not zero).

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::{currency_code::CurrencyCode, signed_money::SignedMoney};
use crate::errors::DomainError;

/// A strictly positive (`> 0`) monetary amount with an associated [`CurrencyCode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SignedMoney")]
pub struct PositiveMoney {
    amount: Decimal,
    currency: CurrencyCode,
}

impl PositiveMoney {
    /// Creates a new `PositiveMoney`, rejecting zero and negative amounts.
    pub fn new(amount: Decimal, currency: CurrencyCode) -> Result<Self, DomainError> {
        if amount <= Decimal::ZERO {
            return Err(DomainError::NonPositiveAmount { amount });
        }
        Ok(Self { amount, currency })
    }

    /// Returns the exact strictly positive decimal amount.
    #[must_use]
    pub fn amount(&self) -> Decimal {
        self.amount
    }

    /// Returns the ISO 4217 currency code.
    #[must_use]
    pub fn currency(&self) -> &CurrencyCode {
        &self.currency
    }
}

/// Narrows a [`SignedMoney`] into `PositiveMoney`, rejecting zero and negative amounts.
impl TryFrom<SignedMoney> for PositiveMoney {
    type Error = DomainError;

    fn try_from(value: SignedMoney) -> Result<Self, Self::Error> {
        Self::new(value.amount(), value.currency().clone())
    }
}

impl fmt::Display for PositiveMoney {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.amount, self.currency)
    }
}
