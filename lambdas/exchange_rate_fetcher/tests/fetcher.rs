//! Layer 2b tests for the scheduled exchange-rate fetch (`specs/domain/exchange-rates.md`
//! `FX-06`; Sprint 5 B3). Providers are stubbed; the store keeps `FX-05` insert-only semantics.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::Mutex;

use domain::{
    errors::DomainError,
    fx::{ExchangeRate, ExchangeRateRepository, RateProvider},
    shared_kernel::CurrencyCode,
};
use exchange_rate_fetcher::{FetchReport, fetch_and_store};
use infrastructure::exchange_rates::{ExchangeRateProvider, ProviderError};

type RowKey = (&'static str, String, String, NaiveDate);

#[derive(Default)]
struct InMemoryRates {
    rows: Mutex<BTreeMap<RowKey, Decimal>>,
}

impl InMemoryRates {
    async fn count(&self, provider: RateProvider) -> usize {
        self.rows
            .lock()
            .await
            .keys()
            .filter(|key| key.0 == provider.as_str())
            .count()
    }
}

impl ExchangeRateRepository for InMemoryRates {
    async fn store_all(&self, rates: &[ExchangeRate]) -> Result<u64, DomainError> {
        let mut rows = self.rows.lock().await;
        let mut inserted = 0;
        for rate in rates {
            let key = (
                rate.provider().as_str(),
                rate.base_currency().to_string(),
                rate.quote_currency().to_string(),
                rate.rate_date(),
            );
            if let std::collections::btree_map::Entry::Vacant(slot) = rows.entry(key) {
                slot.insert(rate.rate());
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    async fn find_candidates(
        &self,
        _base_currency: &CurrencyCode,
        _quote_currency: &CurrencyCode,
        _on_date: NaiveDate,
    ) -> Result<Vec<ExchangeRate>, DomainError> {
        Ok(Vec::new())
    }
}

struct StubProvider {
    provider: RateProvider,
    /// `None` answers like an HTTP 503.
    rates: Option<Vec<ExchangeRate>>,
}

impl ExchangeRateProvider for StubProvider {
    fn provider(&self) -> RateProvider {
        self.provider
    }

    async fn fetch_rates(&self, _on_date: NaiveDate) -> Result<Vec<ExchangeRate>, ProviderError> {
        self.rates.clone().ok_or(ProviderError::Status {
            provider: self.provider.as_str(),
            status: 503,
        })
    }
}

#[tokio::test]
async fn fx_06_both_providers_store_their_rows_and_a_second_run_stores_nothing() {
    let repo = InMemoryRates::default();
    let (bnm, ecb) = (bnm_ok(), ecb_ok());
    let mut failures = Vec::new();

    let first = fetch_and_store(&repo, &bnm, &ecb, today(), |p| failures.push(p)).await;
    assert_eq!(
        first.ok(),
        Some(FetchReport {
            bnm_inserted: 2,
            ecb_inserted: 1
        })
    );
    assert_eq!(repo.count(RateProvider::Bnm).await, 2);
    assert_eq!(repo.count(RateProvider::Ecb).await, 1);

    // (c) same day again: insert-only store, nothing new, still Ok.
    let second = fetch_and_store(&repo, &bnm, &ecb, today(), |p| failures.push(p)).await;
    assert_eq!(second.ok(), Some(FetchReport::default()));
    assert!(failures.is_empty());
}

#[tokio::test]
async fn fx_06_a_failing_provider_keeps_the_other_rows_fails_the_run_and_emits_the_metric() {
    let repo = InMemoryRates::default();
    let ecb_down = StubProvider {
        provider: RateProvider::Ecb,
        rates: None,
    };
    let mut failures = Vec::new();

    let result = fetch_and_store(&repo, &bnm_ok(), &ecb_down, today(), |p| failures.push(p)).await;

    assert!(matches!(result, Err(DomainError::Internal { .. })));
    assert_eq!(repo.count(RateProvider::Bnm).await, 2);
    assert_eq!(repo.count(RateProvider::Ecb).await, 0);
    assert_eq!(failures, vec![RateProvider::Ecb]);
}

fn bnm_ok() -> StubProvider {
    StubProvider {
        provider: RateProvider::Bnm,
        rates: Some(vec![
            rate(RateProvider::Bnm, "MDL", "EUR", dec!(19.3456), today()),
            rate(RateProvider::Bnm, "MDL", "USD", dec!(18.40), today()),
        ]),
    }
}

fn ecb_ok() -> StubProvider {
    let ecb_date = today().pred_opt().unwrap_or(NaiveDate::MIN);
    StubProvider {
        provider: RateProvider::Ecb,
        rates: Some(vec![rate(
            RateProvider::Ecb,
            "USD",
            "EUR",
            dec!(1.0512),
            ecb_date,
        )]),
    }
}

fn rate(
    provider: RateProvider,
    base: &str,
    quote: &str,
    value: Decimal,
    day: NaiveDate,
) -> ExchangeRate {
    ExchangeRate::new(provider, c(base), c(quote), value, day)
        .unwrap_or_else(|err| panic!("fixture rate: {err:?}"))
}

fn c(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).unwrap_or_else(|_| unreachable!())
}

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 10).unwrap_or(NaiveDate::MIN)
}
