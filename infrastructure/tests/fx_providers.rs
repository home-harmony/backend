//! Blind spec-backed tests for the exchange-rate provider parsers
//! (`specs/domain/exchange-rates.md` `FX-02`, `FX-03`; Sprint 5 B3). Fixtures are recorded
//! response bodies; no network.

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use domain::fx::{ExchangeRate, RateProvider};
use infrastructure::exchange_rates::{BnmProvider, FrankfurterProvider, ProviderError};

/// BNM export for 10.12.2026: title, header, data rows (CRLF, `;`, comma decimals).
const BNM_FIXTURE: &str = "Official exchange rate of Moldovan Leu valid from 10.12.2026\r\n\
Currency;Code;Abbr;Nominal;Rate\r\n\
Euro;978;EUR;1;19,3456\r\n\
Japanese Yen;392;JPY;100;10,8418\r\n\
Russian Ruble;643;RUB;10;2,1405\r\n";

const BNM_BAD_FIXTURE: &str = "Currency;Code;Abbr;Nominal;Rate\r\nEuro;978;EUR;1;abc\r\n";

const FRANKFURTER_FIXTURE: &str =
    r#"{"amount":1.0,"base":"EUR","date":"2026-12-09","rates":{"USD":1.0512,"GBP":0.8312}}"#;

#[test]
fn fx_02_bnm_csv_parses_nominal_scaled_mdl_rates_and_rejects_the_whole_file_on_a_bad_row() {
    let requested = d(2026, 12, 10);
    let rates = BnmProvider::parse(BNM_FIXTURE, requested).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(rates.len(), 3);
    assert!(rates.iter().all(|rate| rate.provider() == RateProvider::Bnm
        && rate.base_currency().as_str() == "MDL"
        && rate.rate_date() == requested));
    assert_eq!(rate_of(&rates, "EUR"), Some(dec!(19.3456)));
    assert_eq!(rate_of(&rates, "JPY"), Some(dec!(0.108418)));
    assert_eq!(rate_of(&rates, "RUB"), Some(dec!(0.21405)));

    assert!(matches!(
        BnmProvider::parse(BNM_BAD_FIXTURE, requested),
        Err(ProviderError::Parse { .. })
    ));
}

#[test]
fn fx_03_frankfurter_json_gives_ecb_rows_quoted_in_eur_dated_by_the_body_without_floats() {
    let rates =
        FrankfurterProvider::parse(FRANKFURTER_FIXTURE).unwrap_or_else(|err| panic!("{err}"));

    assert_eq!(rates.len(), 2);
    assert!(rates.iter().all(|rate| rate.provider() == RateProvider::Ecb
        && rate.quote_currency().as_str() == "EUR"
        && rate.rate_date() == d(2026, 12, 9)));
    let usd = base_rate_of(&rates, "USD");
    assert_eq!(usd, Some(dec!(1.0512)));
    // Exact text, not an f64 round-trip: same digits and scale.
    assert_eq!(usd.map(|rate| rate.to_string()), Some("1.0512".to_owned()));
    assert_eq!(base_rate_of(&rates, "GBP"), Some(dec!(0.8312)));
}

fn rate_of(rates: &[ExchangeRate], quote: &str) -> Option<Decimal> {
    rates
        .iter()
        .find(|rate| rate.quote_currency().as_str() == quote)
        .map(ExchangeRate::rate)
}

fn base_rate_of(rates: &[ExchangeRate], base: &str) -> Option<Decimal> {
    rates
        .iter()
        .find(|rate| rate.base_currency().as_str() == base)
        .map(ExchangeRate::rate)
}

fn d(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap_or(NaiveDate::MIN)
}
