//! # Foreign exchange (`fx`)
//!
//! Official exchange rates and the rate-lookup rule (ADR-0016 amendment 2026-12-10,
//! `specs/domain/exchange-rates.md` FX-01..07). Imports `shared_kernel` only (ADR-0023
//! amendment 2026-12-10); the HTTP provider adapters stay in `infrastructure`.
//!
//! Rate convention: one stored rate means `1 quote_currency = rate base_currency`, where
//! `base_currency` is the family's home currency (e.g. MDL).
//!
//! Sprint 5 B0 adds the module skeleton; B3 adds the rate value type, the lookup
//! (direct → inverse → cross via MDL) and its ports.

/// Source of an official exchange rate, stored in `exchange_rates.provider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateProvider {
    /// National Bank of Moldova (official MDL rates).
    Bnm,
    /// European Central Bank (EUR reference rates).
    Ecb,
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
}
