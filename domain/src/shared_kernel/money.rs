//! Generic float-free currency-tagged money (`ADR-0005`, `ADR-0006`, `ADR-0008`).
//!
//! [`Money<S>`] enforces sign invariants at compile time via sealed marker types:
//! - [`AnySign`] ([`SignedMoney`]): negative, zero, and positive amounts (account balances, snapshots, FX spread).
//! - [`NonNegative`] ([`NonNegativeMoney`]): `>= 0` amounts (loan balances, payment portions, extra budget).
//! - [`Positive`] ([`PositiveMoney`]): `> 0` amounts (ledger transaction legs, credit limits, loan principals/payments).

use std::fmt;
use std::marker::PhantomData;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::currency_code::CurrencyCode;
use crate::errors::DomainError;

mod sealed {
    use rust_decimal::Decimal;

    use crate::errors::DomainError;

    pub trait MoneyConstraint {
        fn validate(amount: Decimal) -> Result<(), DomainError>;
    }
}

/// Marker permitting negative, zero, and positive monetary amounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnySign;

/// Marker enforcing non-negative (`>= 0`) monetary amounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NonNegative;

/// Marker enforcing strictly positive (`> 0`) monetary amounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Positive;

/// Float-free currency-tagged monetary value parameterized by compile-time sign constraint `S`.
pub struct Money<S = AnySign> {
    amount: Decimal,
    currency: CurrencyCode,
    _sign: PhantomData<S>,
}

/// Signed monetary amount (`< 0 | 0 | > 0`) for derived balances, snapshots, and FX spread.
pub type SignedMoney = Money<AnySign>;

/// Non-negative monetary amount (`>= 0`) for loan balances, payment splits, and budgets.
pub type NonNegativeMoney = Money<NonNegative>;

/// Strictly positive monetary amount (`> 0`) for transaction legs, credit limits, and loan principals.
pub type PositiveMoney = Money<Positive>;

#[derive(Serialize)]
struct MoneyWireRef<'a> {
    amount: Decimal,
    currency: &'a CurrencyCode,
}

#[derive(Deserialize)]
struct MoneyWire {
    amount: Decimal,
    currency: CurrencyCode,
}

impl sealed::MoneyConstraint for AnySign {
    fn validate(_amount: Decimal) -> Result<(), DomainError> {
        Ok(())
    }
}

impl sealed::MoneyConstraint for NonNegative {
    fn validate(amount: Decimal) -> Result<(), DomainError> {
        if amount < Decimal::ZERO {
            return Err(DomainError::NegativeAmount { amount });
        }
        Ok(())
    }
}

impl sealed::MoneyConstraint for Positive {
    fn validate(amount: Decimal) -> Result<(), DomainError> {
        if amount <= Decimal::ZERO {
            return Err(DomainError::NonPositiveAmount { amount });
        }
        Ok(())
    }
}

impl<S> Money<S> {
    const fn from_parts(amount: Decimal, currency: CurrencyCode) -> Self {
        Self {
            amount,
            currency,
            _sign: PhantomData,
        }
    }

    /// Returns the exact decimal amount.
    #[must_use]
    pub const fn amount(&self) -> Decimal {
        self.amount
    }

    /// Returns the ISO 4217 currency code.
    #[must_use]
    pub const fn currency(&self) -> &CurrencyCode {
        &self.currency
    }

    /// Returns `true` when the amount equals zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.amount == Decimal::ZERO
    }

    /// Returns `true` when the amount is strictly negative.
    #[must_use]
    pub fn is_negative(&self) -> bool {
        self.amount < Decimal::ZERO
    }

    /// Returns `true` when the amount is strictly positive.
    #[must_use]
    pub fn is_positive(&self) -> bool {
        self.amount > Decimal::ZERO
    }

    fn assert_same_currency<R>(&self, other: &Money<R>) -> Result<(), DomainError> {
        if self.currency != other.currency {
            return Err(DomainError::CurrencyMismatch {
                expected: self.currency.clone(),
                actual: other.currency.clone(),
            });
        }
        Ok(())
    }

    fn checked_add_amount<R>(
        &self,
        other: &Money<R>,
        operation: &'static str,
    ) -> Result<Decimal, DomainError> {
        self.assert_same_currency(other)?;
        self.amount
            .checked_add(other.amount)
            .ok_or(DomainError::ArithmeticOverflow { operation })
    }
}

impl Money<AnySign> {
    /// Creates a signed monetary amount from any `Decimal` and currency.
    #[must_use]
    pub const fn new(amount: Decimal, currency: CurrencyCode) -> Self {
        Self::from_parts(amount, currency)
    }

    /// Creates a zero-value `SignedMoney` in the given currency.
    #[must_use]
    pub const fn zero(currency: CurrencyCode) -> Self {
        Self::from_parts(Decimal::ZERO, currency)
    }

    /// Adds two `SignedMoney` values, enforcing matching currencies and overflow checks.
    pub fn add(&self, other: &Self) -> Result<Self, DomainError> {
        let amount = self.checked_add_amount(other, "signed money addition")?;
        Ok(Self::from_parts(amount, self.currency.clone()))
    }

    /// Subtracts `other` from `self`, enforcing matching currencies and overflow checks.
    pub fn sub(&self, other: &Self) -> Result<Self, DomainError> {
        self.assert_same_currency(other)?;
        let amount =
            self.amount
                .checked_sub(other.amount)
                .ok_or(DomainError::ArithmeticOverflow {
                    operation: "signed money subtraction",
                })?;
        Ok(Self::from_parts(amount, self.currency.clone()))
    }

    /// Negates this `SignedMoney` amount (`-amount`).
    pub fn negate(&self) -> Result<Self, DomainError> {
        let amount = self.amount.checked_mul(Decimal::NEGATIVE_ONE).ok_or(
            DomainError::ArithmeticOverflow {
                operation: "signed money negation",
            },
        )?;
        Ok(Self::from_parts(amount, self.currency.clone()))
    }
}

impl Money<NonNegative> {
    /// Creates a `NonNegativeMoney`, rejecting negative amounts.
    pub fn new(amount: Decimal, currency: CurrencyCode) -> Result<Self, DomainError> {
        <NonNegative as sealed::MoneyConstraint>::validate(amount)?;
        Ok(Self::from_parts(amount, currency))
    }

    /// Creates a zero-value `NonNegativeMoney` in the given currency.
    #[must_use]
    pub const fn zero(currency: CurrencyCode) -> Self {
        Self::from_parts(Decimal::ZERO, currency)
    }

    /// Adds two `NonNegativeMoney` values, enforcing matching currencies and overflow checks.
    pub fn add(&self, other: &Self) -> Result<Self, DomainError> {
        let amount = self.checked_add_amount(other, "non-negative money addition")?;
        Ok(Self::from_parts(amount, self.currency.clone()))
    }

    /// Adds a `PositiveMoney` to this `NonNegativeMoney`, yielding a `PositiveMoney`.
    pub fn add_positive(&self, other: &PositiveMoney) -> Result<PositiveMoney, DomainError> {
        let amount = self.checked_add_amount(other, "non-negative money addition")?;
        Ok(PositiveMoney::from_parts(amount, self.currency.clone()))
    }

    /// Subtracts `other` from `self`, rejecting currency mismatch, overflow, or negative result.
    pub fn checked_sub(&self, other: &Self) -> Result<Self, DomainError> {
        self.assert_same_currency(other)?;
        let amount =
            self.amount
                .checked_sub(other.amount)
                .ok_or(DomainError::ArithmeticOverflow {
                    operation: "non-negative money subtraction",
                })?;
        Self::new(amount, self.currency.clone())
    }

    /// Widens this `NonNegativeMoney` into `SignedMoney`.
    #[must_use]
    pub fn into_signed(self) -> SignedMoney {
        SignedMoney::from_parts(self.amount, self.currency)
    }
}

impl Money<Positive> {
    /// Creates a `PositiveMoney`, rejecting zero and negative amounts.
    pub fn new(amount: Decimal, currency: CurrencyCode) -> Result<Self, DomainError> {
        <Positive as sealed::MoneyConstraint>::validate(amount)?;
        Ok(Self::from_parts(amount, currency))
    }

    /// Adds two `PositiveMoney` values, enforcing matching currencies and overflow checks.
    pub fn add(&self, other: &Self) -> Result<Self, DomainError> {
        let amount = self.checked_add_amount(other, "positive money addition")?;
        Ok(Self::from_parts(amount, self.currency.clone()))
    }

    /// Widens this `PositiveMoney` into `NonNegativeMoney`.
    #[must_use]
    pub fn into_non_negative(self) -> NonNegativeMoney {
        NonNegativeMoney::from_parts(self.amount, self.currency)
    }

    /// Widens this `PositiveMoney` into `SignedMoney`.
    #[must_use]
    pub fn into_signed(self) -> SignedMoney {
        SignedMoney::from_parts(self.amount, self.currency)
    }
}

impl<S> Clone for Money<S> {
    fn clone(&self) -> Self {
        Self::from_parts(self.amount, self.currency.clone())
    }
}

impl<S> fmt::Debug for Money<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Money")
            .field("amount", &self.amount)
            .field("currency", &self.currency)
            .finish()
    }
}

impl<S> fmt::Display for Money<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.amount, self.currency)
    }
}

impl<L, R> PartialEq<Money<R>> for Money<L> {
    fn eq(&self, other: &Money<R>) -> bool {
        self.amount == other.amount && self.currency == other.currency
    }
}

impl<S> Eq for Money<S> {}

impl<S> Serialize for Money<S> {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        MoneyWireRef {
            amount: self.amount,
            currency: &self.currency,
        }
        .serialize(serializer)
    }
}

impl<'de, S: sealed::MoneyConstraint> Deserialize<'de> for Money<S> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = MoneyWire::deserialize(deserializer)?;
        S::validate(wire.amount).map_err(serde::de::Error::custom)?;
        Ok(Self::from_parts(wire.amount, wire.currency))
    }
}

impl From<PositiveMoney> for NonNegativeMoney {
    fn from(value: PositiveMoney) -> Self {
        value.into_non_negative()
    }
}

impl From<PositiveMoney> for SignedMoney {
    fn from(value: PositiveMoney) -> Self {
        value.into_signed()
    }
}

impl From<NonNegativeMoney> for SignedMoney {
    fn from(value: NonNegativeMoney) -> Self {
        value.into_signed()
    }
}

impl TryFrom<SignedMoney> for NonNegativeMoney {
    type Error = DomainError;

    fn try_from(value: SignedMoney) -> Result<Self, Self::Error> {
        Self::new(value.amount, value.currency)
    }
}

impl TryFrom<SignedMoney> for PositiveMoney {
    type Error = DomainError;

    fn try_from(value: SignedMoney) -> Result<Self, Self::Error> {
        Self::new(value.amount, value.currency)
    }
}

impl TryFrom<NonNegativeMoney> for PositiveMoney {
    type Error = DomainError;

    fn try_from(value: NonNegativeMoney) -> Result<Self, Self::Error> {
        Self::new(value.amount, value.currency)
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    fn eur() -> CurrencyCode {
        CurrencyCode::try_new("EUR").unwrap()
    }

    fn usd() -> CurrencyCode {
        CurrencyCode::try_new("USD").unwrap()
    }

    #[test]
    fn non_negative_money_accepts_zero_and_positive_and_rejects_negative() {
        let zero = NonNegativeMoney::zero(eur());
        assert!(zero.is_zero());
        assert!(!zero.is_negative());
        assert!(!zero.is_positive());

        let exact_zero = NonNegativeMoney::new(dec!(0.00), eur()).unwrap();
        assert_eq!(exact_zero, zero);

        let pos = NonNegativeMoney::new(dec!(125.50), eur()).unwrap();
        assert!(pos.is_positive());
        assert_eq!(pos.amount(), dec!(125.50));
        assert_eq!(pos.currency(), &eur());

        let err = NonNegativeMoney::new(dec!(-0.01), eur()).unwrap_err();
        assert_eq!(
            err,
            DomainError::NegativeAmount {
                amount: dec!(-0.01)
            }
        );
    }

    #[test]
    fn non_negative_money_checked_arithmetic_enforces_currency_bounds_and_overflow() {
        let a = NonNegativeMoney::new(dec!(100.00), eur()).unwrap();
        let b = NonNegativeMoney::new(dec!(40.00), eur()).unwrap();
        let p = PositiveMoney::new(dec!(10.00), eur()).unwrap();

        assert_eq!(
            a.add(&b).unwrap(),
            NonNegativeMoney::new(dec!(140.00), eur()).unwrap()
        );
        assert_eq!(
            a.add_positive(&p).unwrap(),
            PositiveMoney::new(dec!(110.00), eur()).unwrap()
        );
        assert_eq!(
            a.checked_sub(&b).unwrap(),
            NonNegativeMoney::new(dec!(60.00), eur()).unwrap()
        );
        assert_eq!(a.checked_sub(&a).unwrap(), NonNegativeMoney::zero(eur()));

        assert_eq!(
            b.checked_sub(&a),
            Err(DomainError::NegativeAmount {
                amount: dec!(-60.00)
            })
        );
        assert!(matches!(
            a.add(&NonNegativeMoney::new(dec!(1.00), usd()).unwrap()),
            Err(DomainError::CurrencyMismatch { .. })
        ));
        assert!(matches!(
            a.checked_sub(&NonNegativeMoney::new(dec!(1.00), usd()).unwrap()),
            Err(DomainError::CurrencyMismatch { .. })
        ));
        assert!(matches!(
            NonNegativeMoney::new(Decimal::MAX, eur())
                .unwrap()
                .add(&NonNegativeMoney::new(dec!(1), eur()).unwrap()),
            Err(DomainError::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn widening_narrowing_and_cross_sign_equality_preserve_values() {
        let pos = PositiveMoney::new(dec!(10.00), usd()).unwrap();
        let non_neg = NonNegativeMoney::from(pos.clone());
        let signed = SignedMoney::from(non_neg.clone());

        assert_eq!(pos, non_neg);
        assert_eq!(non_neg, signed);
        assert_eq!(pos, signed);
        assert_eq!(SignedMoney::from(pos.clone()), signed);

        assert_eq!(NonNegativeMoney::try_from(signed.clone()).unwrap(), non_neg);
        assert_eq!(PositiveMoney::try_from(non_neg).unwrap(), pos);
        assert_eq!(PositiveMoney::try_from(signed).unwrap(), pos);

        let zero = NonNegativeMoney::zero(usd());
        assert_eq!(
            PositiveMoney::try_from(zero),
            Err(DomainError::NonPositiveAmount {
                amount: Decimal::ZERO
            })
        );

        let neg = SignedMoney::new(dec!(-5.00), usd());
        assert_eq!(
            NonNegativeMoney::try_from(neg.clone()),
            Err(DomainError::NegativeAmount {
                amount: dec!(-5.00)
            })
        );
        assert_eq!(
            PositiveMoney::try_from(neg),
            Err(DomainError::NonPositiveAmount {
                amount: dec!(-5.00)
            })
        );
    }

    #[test]
    fn serde_wire_format_is_unchanged_and_validates_sign_constraint() {
        let non_neg = NonNegativeMoney::new(dec!(0.00), eur()).unwrap();
        let json = serde_json::to_value(&non_neg).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "amount": "0.00", "currency": "EUR" })
        );

        let round_tripped: NonNegativeMoney = serde_json::from_value(json).unwrap();
        assert_eq!(round_tripped, non_neg);

        assert!(
            serde_json::from_str::<NonNegativeMoney>(r#"{"amount":"-1.00","currency":"EUR"}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<PositiveMoney>(r#"{"amount":"0.00","currency":"EUR"}"#).is_err()
        );
        assert!(
            serde_json::from_str::<SignedMoney>(r#"{"amount":"-1.00","currency":"EUR"}"#).is_ok()
        );
    }
}
