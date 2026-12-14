//! # Foreign exchange (`fx`)
//!
//! Official exchange rates and the rate-lookup rule (ADR-0016 amendment 2026-12-10,
//! `specs/domain/exchange-rates.md` FX-01..07). Imports `shared_kernel` only (ADR-0023
//! amendment 2026-12-10); the HTTP provider adapters stay in `infrastructure`.
//!
//! Rate convention: one stored rate means `1 quote_currency = rate base_currency`, where
//! `base_currency` is usually the family's home currency (e.g. MDL).

pub mod errors;

pub use errors::FxError;

use std::cmp::Ordering;
use std::future::Future;

use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};

use crate::errors::DomainError;
use crate::shared_kernel::CurrencyCode;

/// Decimal places of a stored or derived rate (`NUMERIC(18,8)`, `FX-01`).
pub const RATE_SCALE: u32 = 8;

/// Currency through which cross rates are derived from `bnm` rows (`FX-04` (g)).
pub const CROSS_CURRENCY: &str = "MDL";

/// Source of an official exchange rate, stored in `exchange_rates.provider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateProvider {
    /// National Bank of Moldova (official MDL rates).
    Bnm,
    /// European Central Bank (EUR reference rates).
    Ecb,
}

/// One official rate: `1 quote_currency = rate base_currency` on `rate_date` (`FX-01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeRate {
    provider: RateProvider,
    base_currency: CurrencyCode,
    quote_currency: CurrencyCode,
    rate: Decimal,
    rate_date: NaiveDate,
}

/// Result of [`lookup_rate`] (`FX-04`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookedUpRate {
    pub rate: Decimal,
    /// Official date of the rate used; for a cross rate, the older of its two legs.
    pub rate_date: NaiveDate,
    pub provider: RateProvider,
    /// `true` for an inverse or cross rate computed from stored rows.
    pub is_derived: bool,
}

/// Storage port for official rates (`FX-05`).
pub trait ExchangeRateRepository: Send + Sync {
    /// Inserts `rates`, skipping any `(provider, base, quote, rate_date)` already stored.
    /// Returns the number of rows actually inserted.
    fn store_all(
        &self,
        rates: &[ExchangeRate],
    ) -> impl Future<Output = Result<u64, DomainError>> + Send;

    /// Returns at least the rows [`lookup_rate`] needs for `(base, quote, on_date)`: per
    /// provider, the latest row on or before `on_date` for the direct pair, the inverse pair,
    /// and the two `MDL` legs of a cross rate. Extra rows are harmless.
    fn find_candidates(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> impl Future<Output = Result<Vec<ExchangeRate>, DomainError>> + Send;
}

impl RateProvider {
    /// Database and wire value (`'bnm'` / `'ecb'`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bnm => "bnm",
            Self::Ecb => "ecb",
        }
    }

    /// Parses a stored provider value.
    pub fn try_from_str(value: &str) -> Result<Self, DomainError> {
        match value.trim() {
            "bnm" => Ok(Self::Bnm),
            "ecb" => Ok(Self::Ecb),
            other => Err(DomainError::Fx(FxError::InvalidExchangeRate {
                reason: format!("unknown provider '{other}'"),
            })),
        }
    }

    /// `bnm` wins over `ecb` for the same pair and date (`FX-04` (a)).
    const fn priority(self) -> u8 {
        match self {
            Self::Bnm => 1,
            Self::Ecb => 0,
        }
    }
}

impl ExchangeRate {
    /// Validates and builds a rate (`FX-01`): `rate > 0`, `base != quote`, rounded half-even to
    /// [`RATE_SCALE`] decimal places.
    pub fn new(
        provider: RateProvider,
        base_currency: CurrencyCode,
        quote_currency: CurrencyCode,
        rate: Decimal,
        rate_date: NaiveDate,
    ) -> Result<Self, DomainError> {
        if base_currency == quote_currency {
            return Err(DomainError::Fx(FxError::InvalidExchangeRate {
                reason: format!("base and quote are both {base_currency}"),
            }));
        }
        let rate = round_rate(rate);
        if rate <= Decimal::ZERO {
            return Err(DomainError::Fx(FxError::InvalidExchangeRate {
                reason: format!("rate must be positive, got {rate}"),
            }));
        }
        Ok(Self {
            provider,
            base_currency,
            quote_currency,
            rate,
            rate_date,
        })
    }

    #[must_use]
    pub const fn provider(&self) -> RateProvider {
        self.provider
    }

    #[must_use]
    pub const fn base_currency(&self) -> &CurrencyCode {
        &self.base_currency
    }

    #[must_use]
    pub const fn quote_currency(&self) -> &CurrencyCode {
        &self.quote_currency
    }

    #[must_use]
    pub const fn rate(&self) -> Decimal {
        self.rate
    }

    #[must_use]
    pub const fn rate_date(&self) -> NaiveDate {
        self.rate_date
    }

    fn is_pair(&self, base: &CurrencyCode, quote: &CurrencyCode) -> bool {
        &self.base_currency == base && &self.quote_currency == quote
    }
}

/// Looks up the rate `1 quote = rate base` valid on `on_date` (`FX-04`, ADR-0016 amendment):
///
/// 1. direct row with the greatest `rate_date <= on_date`, `bnm` before `ecb` on the same date;
/// 2. otherwise the inverse row, as `1 / rate`;
/// 3. otherwise a cross rate from `bnm` rows via `MDL`:
///    `rate(MDL ← quote) / rate(MDL ← base)`, dated by the older leg;
/// 4. otherwise `None`.
#[must_use]
pub fn lookup_rate(
    rows: &[ExchangeRate],
    base: &CurrencyCode,
    quote: &CurrencyCode,
    on_date: NaiveDate,
) -> Option<LookedUpRate> {
    if base == quote {
        return None;
    }
    if let Some(row) = latest(rows, base, quote, on_date, None) {
        return Some(LookedUpRate {
            rate: row.rate,
            rate_date: row.rate_date,
            provider: row.provider,
            is_derived: false,
        });
    }
    if let Some(row) = latest(rows, quote, base, on_date, None) {
        return Some(LookedUpRate {
            rate: round_rate(Decimal::ONE.checked_div(row.rate)?),
            rate_date: row.rate_date,
            provider: row.provider,
            is_derived: true,
        });
    }
    cross_via_mdl(rows, base, quote, on_date)
}

/// Pair label used in `missing_pairs`: `"{quote}/{base}"` (same format as `LN-45`).
#[must_use]
pub fn pair_label(base: &CurrencyCode, quote: &CurrencyCode) -> String {
    format!("{quote}/{base}")
}

/// The cross currency as a [`CurrencyCode`].
#[must_use]
pub fn cross_currency() -> CurrencyCode {
    CurrencyCode::try_new(CROSS_CURRENCY).unwrap_or_else(|_| unreachable!("MDL is a valid code"))
}

fn cross_via_mdl(
    rows: &[ExchangeRate],
    base: &CurrencyCode,
    quote: &CurrencyCode,
    on_date: NaiveDate,
) -> Option<LookedUpRate> {
    let mdl = cross_currency();
    if base == &mdl || quote == &mdl {
        return None;
    }
    let bnm = Some(RateProvider::Bnm);
    let quote_leg = latest(rows, &mdl, quote, on_date, bnm)?;
    let base_leg = latest(rows, &mdl, base, on_date, bnm)?;
    Some(LookedUpRate {
        rate: round_rate(quote_leg.rate.checked_div(base_leg.rate)?),
        rate_date: quote_leg.rate_date.min(base_leg.rate_date),
        provider: RateProvider::Bnm,
        is_derived: true,
    })
}

fn latest<'a>(
    rows: &'a [ExchangeRate],
    base: &CurrencyCode,
    quote: &CurrencyCode,
    on_date: NaiveDate,
    only: Option<RateProvider>,
) -> Option<&'a ExchangeRate> {
    rows.iter()
        .filter(|row| row.is_pair(base, quote) && row.rate_date <= on_date)
        .filter(|row| only.is_none_or(|provider| row.provider == provider))
        .max_by(|a, b| compare_rows(a, b))
}

fn compare_rows(a: &ExchangeRate, b: &ExchangeRate) -> Ordering {
    a.rate_date
        .cmp(&b.rate_date)
        .then(a.provider.priority().cmp(&b.provider.priority()))
}

fn round_rate(rate: Decimal) -> Decimal {
    rate.round_dp_with_strategy(RATE_SCALE, RoundingStrategy::MidpointNearestEven)
}
