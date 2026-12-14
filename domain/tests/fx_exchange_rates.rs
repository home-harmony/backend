//! Blind spec-backed conformance tests for `backend/specs/domain/exchange-rates.md`
//! (`FX-01`, `FX-04`; Sprint 5 B3). Provider parsing (`FX-02`, `FX-03`) and storage (`FX-05`)
//! are tested in `infrastructure/tests`, the fetcher (`FX-06`) and the read API (`FX-07`) in
//! their Lambda crates.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use domain::{
    errors::DomainError,
    fx::{ExchangeRate, FxError, LookedUpRate, RateProvider, lookup_rate, pair_label},
    shared_kernel::CurrencyCode,
};

#[test]
fn fx_01_exchange_rate_requires_a_positive_rate_distinct_currencies_and_8_decimal_places() {
    let ok = ExchangeRate::new(RateProvider::Bnm, c("MDL"), c("EUR"), dec!(19.3456), d(10));
    let rate = ok.unwrap_or_else(|err| panic!("(a) {err:?}"));
    assert_eq!(rate.rate(), dec!(19.3456));
    assert_eq!(rate.provider(), RateProvider::Bnm);

    for bad in [dec!(0), dec!(-1.5)] {
        assert!(matches!(
            ExchangeRate::new(RateProvider::Bnm, c("MDL"), c("EUR"), bad, d(10)),
            Err(DomainError::Fx(FxError::InvalidExchangeRate { .. }))
        ));
    }
    assert!(matches!(
        ExchangeRate::new(RateProvider::Ecb, c("EUR"), c("EUR"), dec!(1), d(10)),
        Err(DomainError::Fx(FxError::InvalidExchangeRate { .. }))
    ));

    let rounded = ExchangeRate::new(
        RateProvider::Bnm,
        c("MDL"),
        c("JPY"),
        dec!(0.123456789),
        d(10),
    )
    .unwrap_or_else(|err| panic!("(d) {err:?}"));
    assert_eq!(rounded.rate(), dec!(0.12345679));
}

#[test]
fn fx_04_lookup_prefers_direct_then_inverse_then_cross_via_mdl_on_or_before_the_date() {
    let rows = [
        row(RateProvider::Bnm, "MDL", "EUR", dec!(19.30), 8),
        row(RateProvider::Bnm, "MDL", "EUR", dec!(19.35), 10),
        row(RateProvider::Ecb, "MDL", "EUR", dec!(19.40), 10),
        row(RateProvider::Bnm, "MDL", "USD", dec!(18.40), 10),
        row(RateProvider::Bnm, "MDL", "RON", dec!(4.05), 9),
        row(RateProvider::Ecb, "USD", "EUR", dec!(1.0512), 9),
    ];
    let look = |base: &str, quote: &str, day: u32| lookup_rate(&rows, &c(base), &c(quote), d(day));

    // (a) direct, bnm beats ecb on the same date.
    assert_eq!(
        look("MDL", "EUR", 10),
        Some(rate(dec!(19.35), 10, RateProvider::Bnm, false))
    );
    // (b) greatest rate_date <= on_date.
    assert_eq!(
        look("MDL", "EUR", 9),
        Some(rate(dec!(19.30), 8, RateProvider::Bnm, false))
    );
    // (c) nothing on or before the date.
    assert_eq!(look("MDL", "EUR", 7), None);
    // (d) inverse.
    assert_eq!(
        look("EUR", "MDL", 10),
        Some(rate(dec!(0.05167959), 10, RateProvider::Bnm, true))
    );
    // (e) a direct row beats a cross rate.
    assert_eq!(
        look("USD", "EUR", 10),
        Some(rate(dec!(1.0512), 9, RateProvider::Ecb, false))
    );
    // (f) inverse of the ecb row.
    assert_eq!(
        look("EUR", "USD", 10),
        Some(rate(dec!(0.95129376), 9, RateProvider::Ecb, true))
    );
    // (g) cross via MDL from bnm rows, dated by the older leg.
    assert_eq!(
        look("RON", "USD", 10),
        Some(rate(dec!(4.54320988), 9, RateProvider::Bnm, true))
    );
    // (h) no row at all.
    assert_eq!(look("MDL", "GBP", 10), None);
    // Same-currency lookup returns None.
    assert_eq!(look("MDL", "MDL", 10), None);
}

#[test]
fn rate_provider_round_trips_wire_strings_and_rejects_unknown() {
    assert_eq!(RateProvider::Bnm.as_str(), "bnm");
    assert_eq!(RateProvider::Ecb.as_str(), "ecb");
    assert_eq!(RateProvider::try_from_str("bnm"), Ok(RateProvider::Bnm));
    assert_eq!(RateProvider::try_from_str(" ecb "), Ok(RateProvider::Ecb));
    assert!(matches!(
        RateProvider::try_from_str("fed"),
        Err(DomainError::Fx(FxError::InvalidExchangeRate { .. }))
    ));
}

#[test]
fn exchange_rate_accessors_and_pair_label_match_inputs() {
    let entry = row(RateProvider::Ecb, "EUR", "USD", dec!(1.0512), 9);
    assert_eq!(entry.base_currency(), &c("EUR"));
    assert_eq!(entry.quote_currency(), &c("USD"));
    assert_eq!(entry.rate_date(), d(9));
    assert_eq!(pair_label(&c("MDL"), &c("EUR")), "EUR/MDL");
}

fn rate(value: Decimal, day: u32, provider: RateProvider, is_derived: bool) -> LookedUpRate {
    LookedUpRate {
        rate: value,
        rate_date: d(day),
        provider,
        is_derived,
    }
}

fn row(provider: RateProvider, base: &str, quote: &str, value: Decimal, day: u32) -> ExchangeRate {
    ExchangeRate::new(provider, c(base), c(quote), value, d(day))
        .unwrap_or_else(|err| panic!("fixture row: {err:?}"))
}

fn c(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).unwrap_or_else(|_| unreachable!())
}

fn d(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, day).unwrap_or(NaiveDate::MIN)
}
