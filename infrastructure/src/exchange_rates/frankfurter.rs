//! ECB reference rates through the Frankfurter API (`FX-03`):
//! `{"amount":1.0,"base":"EUR","date":"2026-12-09","rates":{"USD":1.0512,...}}`.
//!
//! The body's `rates` mean `1 EUR = rate X`, which in our convention (`1 quote = rate base`) is
//! `base = X, quote = EUR`. The rate date is the one in the body: ECB has no rate for weekends,
//! holidays, or "today" before its afternoon publication.

use std::collections::BTreeMap;
use std::str::FromStr;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::value::RawValue;

use domain::fx::{ExchangeRate, RateProvider};
use domain::shared_kernel::CurrencyCode;

use super::{ExchangeRateProvider, ProviderError, get_text};

const NAME: &str = "ecb";

/// Fetches `{base_url}/{YYYY-MM-DD}?from=EUR` (latest ECB date on or before it).
#[derive(Debug, Clone)]
pub struct FrankfurterProvider {
    client: reqwest::Client,
    base_url: String,
}

#[derive(Deserialize)]
struct Body {
    base: String,
    date: NaiveDate,
    rates: BTreeMap<String, Box<RawValue>>,
}

impl FrankfurterProvider {
    #[must_use]
    pub fn new(client: reqwest::Client, base_url: impl Into<String>) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Parses a Frankfurter response (`FX-03`). Numbers go from their JSON text straight into
    /// `Decimal`, never through `f64`.
    pub fn parse(body: &str) -> Result<Vec<ExchangeRate>, ProviderError> {
        let parsed: Body =
            serde_json::from_str(body).map_err(|err| parse_error(err.to_string()))?;
        let eur =
            CurrencyCode::try_new(&parsed.base).map_err(|err| parse_error(err.to_string()))?;
        let mut rates = Vec::with_capacity(parsed.rates.len());
        for (code, raw) in &parsed.rates {
            let currency =
                CurrencyCode::try_new(code).map_err(|err| parse_error(format!("{code}: {err}")))?;
            let value = Decimal::from_str(raw.get())
                .or_else(|_| Decimal::from_scientific(raw.get()))
                .map_err(|err| parse_error(format!("{code} '{}': {err}", raw.get())))?;
            let rate =
                ExchangeRate::new(RateProvider::Ecb, currency, eur.clone(), value, parsed.date)
                    .map_err(|err| parse_error(format!("{code}: {err}")))?;
            rates.push(rate);
        }
        if rates.is_empty() {
            return Err(parse_error("no rates".to_owned()));
        }
        Ok(rates)
    }
}

impl ExchangeRateProvider for FrankfurterProvider {
    fn provider(&self) -> RateProvider {
        RateProvider::Ecb
    }

    async fn fetch_rates(&self, on_date: NaiveDate) -> Result<Vec<ExchangeRate>, ProviderError> {
        let url = format!("{}/{}?from=EUR", self.base_url, on_date.format("%Y-%m-%d"));
        let body = get_text(&self.client, NAME, &url).await?;
        Self::parse(&body)
    }
}

fn parse_error(message: String) -> ProviderError {
    ProviderError::Parse {
        provider: NAME,
        message,
    }
}
