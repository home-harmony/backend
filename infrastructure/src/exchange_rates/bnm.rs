//! National Bank of Moldova official rates (`FX-02`): semicolon-separated CSV with comma
//! decimals, CRLF line endings, and a nominal per row (`Japanese Yen;392;JPY;100;10,8418`).

use std::str::FromStr;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use domain::fx::{ExchangeRate, RateProvider, cross_currency};
use domain::shared_kernel::CurrencyCode;

use super::{ExchangeRateProvider, ProviderError, get_text};

const NAME: &str = "bnm";

/// Fetches `{base_url}/en/export-official-exchange-rates?date=DD.MM.YYYY`.
#[derive(Debug, Clone)]
pub struct BnmProvider {
    client: reqwest::Client,
    base_url: String,
}

impl BnmProvider {
    #[must_use]
    pub fn new(client: reqwest::Client, base_url: impl Into<String>) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Parses a BNM CSV export for `requested_date` (`FX-02`).
    ///
    /// Data rows are `Currency;Code;Abbr;Nominal;Rate` with a numeric ISO code; header and
    /// footer lines are skipped. The rate per unit is `Rate / Nominal`, `base = MDL`. Any bad
    /// data row fails the whole file (official data is all-or-nothing), and so does a file
    /// without rows.
    pub fn parse(
        body: &str,
        requested_date: NaiveDate,
    ) -> Result<Vec<ExchangeRate>, ProviderError> {
        let mdl = cross_currency();
        let mut rates = Vec::new();
        for (index, line) in body.lines().enumerate() {
            let fields: Vec<&str> = line.trim().split(';').map(str::trim).collect();
            if !is_data_row(&fields) {
                continue;
            }
            let rate = parse_row(&fields, &mdl, requested_date)
                .map_err(|message| parse_error(format!("line {}: {message}", index + 1)))?;
            rates.push(rate);
        }
        if rates.is_empty() {
            return Err(parse_error("no rate rows".to_owned()));
        }
        Ok(rates)
    }
}

impl ExchangeRateProvider for BnmProvider {
    fn provider(&self) -> RateProvider {
        RateProvider::Bnm
    }

    async fn fetch_rates(&self, on_date: NaiveDate) -> Result<Vec<ExchangeRate>, ProviderError> {
        let url = format!(
            "{}/en/export-official-exchange-rates?date={}",
            self.base_url,
            on_date.format("%d.%m.%Y")
        );
        let body = get_text(&self.client, NAME, &url).await?;
        Self::parse(&body, on_date)
    }
}

/// A data row has 5 fields and a 3-digit numeric ISO code (the header says `Code`).
fn is_data_row(fields: &[&str]) -> bool {
    fields.len() == 5 && fields[1].len() == 3 && fields[1].bytes().all(|b| b.is_ascii_digit())
}

fn parse_row(
    fields: &[&str],
    mdl: &CurrencyCode,
    rate_date: NaiveDate,
) -> Result<ExchangeRate, String> {
    let quote = CurrencyCode::try_new(fields[2]).map_err(|err| err.to_string())?;
    let nominal = comma_decimal(fields[3])?;
    let rate = comma_decimal(fields[4])?;
    if nominal <= Decimal::ZERO {
        return Err(format!("nominal must be positive, got {nominal}"));
    }
    let per_unit = rate
        .checked_div(nominal)
        .ok_or_else(|| "rate / nominal overflowed".to_owned())?;
    ExchangeRate::new(RateProvider::Bnm, mdl.clone(), quote, per_unit, rate_date)
        .map_err(|err| err.to_string())
}

fn comma_decimal(raw: &str) -> Result<Decimal, String> {
    Decimal::from_str(&raw.replace(',', ".")).map_err(|err| format!("'{raw}': {err}"))
}

fn parse_error(message: String) -> ProviderError {
    ProviderError::Parse {
        provider: NAME,
        message,
    }
}
