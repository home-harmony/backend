//! Exchange-rate providers (ADR-0016 and its amendment 2026-12-10): HTTP adapters that fetch
//! official daily rates and turn them into [`domain::fx::ExchangeRate`]s.
//!
//! Both providers run on every fetch, each for its own pairs: [`BnmProvider`] stores
//! `base = MDL` rows for every currency the National Bank of Moldova lists, and
//! [`FrankfurterProvider`] stores the ECB rows against EUR. Parsing is separate from I/O
//! (`parse` functions), so the formats are tested against recorded fixtures without network.

mod bnm;
mod frankfurter;

use std::future::Future;
use std::time::Duration;

use chrono::NaiveDate;
use domain::fx::{ExchangeRate, RateProvider};

pub use bnm::BnmProvider;
pub use frankfurter::FrankfurterProvider;

/// Default BNM site root (`EXCHANGE_RATE_BNM_BASE_URL` overrides it).
pub const DEFAULT_BNM_BASE_URL: &str = "https://www.bnm.md";
/// Default Frankfurter (ECB) API root (`EXCHANGE_RATE_FRANKFURTER_BASE_URL` overrides it).
pub const DEFAULT_FRANKFURTER_BASE_URL: &str = "https://api.frankfurter.app";

/// Per-request timeout; the fetcher Lambda must finish well inside its own timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a provider produced no rates. Nothing from a failed fetch is stored (all-or-nothing).
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("{provider} request failed: {message}")]
    Http {
        provider: &'static str,
        message: String,
    },
    #[error("{provider} answered HTTP {status}")]
    Status { provider: &'static str, status: u16 },
    #[error("{provider} response could not be parsed: {message}")]
    Parse {
        provider: &'static str,
        message: String,
    },
}

/// A source of official daily rates (ADR-0016). Lives in `infrastructure`: the domain has no I/O.
pub trait ExchangeRateProvider: Send + Sync {
    /// Which provider the rates come from.
    fn provider(&self) -> RateProvider;

    /// Fetches the rates published for `on_date` (or the provider's latest date before it).
    fn fetch_rates(
        &self,
        on_date: NaiveDate,
    ) -> impl Future<Output = Result<Vec<ExchangeRate>, ProviderError>> + Send;
}

/// Shared HTTP client for providers (rustls, request timeout, no default headers).
pub fn http_client() -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent("familyledger-exchange-rate-fetcher")
        .build()
        .map_err(|err| ProviderError::Http {
            provider: "client",
            message: err.to_string(),
        })
}

/// GETs `url` and returns the body text, mapping transport and status failures.
async fn get_text(
    client: &reqwest::Client,
    provider: &'static str,
    url: &str,
) -> Result<String, ProviderError> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| ProviderError::Http {
            provider,
            message: err.to_string(),
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(ProviderError::Status {
            provider,
            status: status.as_u16(),
        });
    }
    response.text().await.map_err(|err| ProviderError::Http {
        provider,
        message: err.to_string(),
    })
}
