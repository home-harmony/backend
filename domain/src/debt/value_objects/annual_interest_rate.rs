//! Exact float-free `AnnualInterestRate` value object (`VO-22`, `ADR-0008`).
//!
//! Stored internally (and in `NUMERIC(8,6)`) as a **fraction** in `0..=9.999999`
//! (`0.2499` = 24.99 %), and converted cleanly to/from percent strings (`"24.99"`) on the wire.

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{debt::DebtError, errors::DomainError};

const MAX_FRACTION_SCALE: u32 = 6;
const HUNDRED: Decimal = Decimal::from_parts(100, 0, 0, false, 0);
const MAX_PERCENT: Decimal = Decimal::from_parts(9_999_999, 0, 0, false, 4);
const MAX_FRACTION: Decimal = Decimal::from_parts(9_999_999, 0, 0, false, 6);

/// Annual interest rate stored as an exact decimal fraction (`0 ..= 9.999999`, scale `<= 6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct AnnualInterestRate(Decimal);

impl AnnualInterestRate {
    /// Constructs an `AnnualInterestRate` from a decimal fraction in `0..=9.999999` (<= 6 dp).
    pub fn from_fraction(fraction: Decimal) -> Result<Self, DomainError> {
        if fraction < Decimal::ZERO || fraction > MAX_FRACTION {
            return Err(DomainError::Debt(DebtError::InvalidInterestRate {
                reason: format!("interest rate fraction {fraction} must be within 0..=9.999999"),
            }));
        }
        let normalized = fraction.normalize();
        if normalized.scale() > MAX_FRACTION_SCALE {
            return Err(DomainError::Debt(DebtError::InvalidInterestRate {
                reason: format!(
                    "interest rate fraction {fraction} exceeds {MAX_FRACTION_SCALE} decimal places"
                ),
            }));
        }
        Ok(Self(normalized))
    }

    /// Constructs an `AnnualInterestRate` from a percentage (`0..=999.9999`, `percent / 100` <= 6 dp).
    pub fn from_percent(percent: Decimal) -> Result<Self, DomainError> {
        if percent < Decimal::ZERO || percent > MAX_PERCENT {
            return Err(DomainError::Debt(DebtError::InvalidInterestRate {
                reason: format!("interest rate percent {percent} must be within 0..=999.9999"),
            }));
        }
        let fraction = percent.checked_div(HUNDRED).ok_or_else(|| {
            DomainError::Debt(DebtError::InvalidInterestRate {
                reason: "interest rate division overflow".to_owned(),
            })
        })?;
        Self::from_fraction(fraction)
    }

    /// Parses a trimmed percent string (e.g. `"24.99"`) into an `AnnualInterestRate`.
    pub fn from_percent_str(raw: &str) -> Result<Self, DomainError> {
        let trimmed = raw.trim();
        let percent = trimmed.parse::<Decimal>().map_err(|_| {
            DomainError::Debt(DebtError::InvalidInterestRate {
                reason: format!("invalid interest rate percent '{trimmed}'"),
            })
        })?;
        Self::from_percent(percent)
    }

    /// Returns the stored decimal fraction (`0.2499` for 24.99 %).
    #[must_use]
    pub const fn as_fraction(&self) -> Decimal {
        self.0
    }

    /// Returns the normalized percentage `Decimal` (`24.99` for `0.2499`).
    #[must_use]
    pub fn to_percent(&self) -> Decimal {
        if self.0.is_zero() {
            return Decimal::ZERO;
        }
        (self.0 * HUNDRED).normalize()
    }

    /// Formats the percentage without trailing zeros (`"24.99"`, `"0"`, `"5"`).
    #[must_use]
    pub fn to_percent_string(&self) -> String {
        self.to_percent().to_string()
    }
}

impl<'de> Deserialize<'de> for AnnualInterestRate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fraction = <Decimal as Deserialize<'de>>::deserialize(deserializer)?;
        Self::from_fraction(fraction).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for AnnualInterestRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", self.to_percent_string())
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    #[test]
    fn converts_between_percent_and_fraction_exactly() {
        let r1 = AnnualInterestRate::from_percent_str("24.99").unwrap();
        assert_eq!(r1.as_fraction(), dec!(0.2499));
        assert_eq!(r1.to_percent_string(), "24.99");
        assert_eq!(
            AnnualInterestRate::from_percent_str(&r1.to_percent_string()).unwrap(),
            r1
        );

        let r_zero = AnnualInterestRate::from_percent_str("0").unwrap();
        assert_eq!(r_zero.as_fraction(), dec!(0));
        assert_eq!(r_zero.to_percent_string(), "0");

        let r_five = AnnualInterestRate::from_percent_str(" 5.00 ").unwrap();
        assert_eq!(r_five.as_fraction(), dec!(0.05));
        assert_eq!(r_five.to_percent_string(), "5");

        let r_max = AnnualInterestRate::from_percent(dec!(999.9999)).unwrap();
        assert_eq!(r_max.as_fraction(), dec!(9.999999));
        assert_eq!(r_max.to_percent_string(), "999.9999");
    }

    #[test]
    fn rejects_out_of_range_or_overly_precise_rates() {
        for bad in ["1000", "-0.01", "24.99991", "", "abc"] {
            assert!(matches!(
                AnnualInterestRate::from_percent_str(bad),
                Err(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
            ));
        }

        assert!(matches!(
            AnnualInterestRate::from_fraction(dec!(10.0)),
            Err(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
        ));
        assert!(matches!(
            AnnualInterestRate::from_fraction(dec!(-0.000001)),
            Err(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
        ));
        assert!(matches!(
            AnnualInterestRate::from_fraction(dec!(0.1234567)),
            Err(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
        ));
    }

    #[test]
    fn serde_round_trips_fraction_and_rejects_invalid_values() {
        let rate = AnnualInterestRate::from_percent(dec!(12.5)).unwrap();
        let json = serde_json::to_string(&rate).unwrap();
        assert_eq!(json, "\"0.125\"");
        let parsed: AnnualInterestRate = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, rate);

        assert!(serde_json::from_str::<AnnualInterestRate>("\"10.00\"").is_err());
        assert!(serde_json::from_str::<AnnualInterestRate>("\"-0.01\"").is_err());
    }
}
