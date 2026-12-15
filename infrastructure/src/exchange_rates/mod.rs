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
/// Maximum allowed response payload size (`1 MiB`) when fetching daily FX rates.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Maximum HTTP redirect hops permitted per fetch.
const MAX_REDIRECTS: usize = 3;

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

/// Shared HTTP client for providers (rustls, timeout, bounded redirects, no HTTPS downgrade).
pub fn http_client() -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::custom(redirect_policy))
        .user_agent("familyledger-exchange-rate-fetcher")
        .build()
        .map_err(|err| ProviderError::Http {
            provider: "client",
            message: err.to_string(),
        })
}

fn redirect_policy(attempt: reqwest::redirect::Attempt<'_>) -> reqwest::redirect::Action {
    if attempt.previous().len() >= MAX_REDIRECTS {
        return attempt.error("too many redirects");
    }
    let from_https = attempt.previous().iter().any(|u| u.scheme() == "https");
    if from_https && attempt.url().scheme() != "https" {
        return attempt.error("HTTPS downgrade redirect blocked");
    }
    attempt.follow()
}

/// GETs `url` and returns the body text capped at [`MAX_RESPONSE_BYTES`].
async fn get_text(
    client: &reqwest::Client,
    provider: &'static str,
    url: &str,
) -> Result<String, ProviderError> {
    let mut response = client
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
    read_capped_utf8(&mut response, provider).await
}

async fn read_capped_utf8(
    response: &mut reqwest::Response,
    provider: &'static str,
) -> Result<String, ProviderError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| ProviderError::Http {
        provider,
        message: err.to_string(),
    })? {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(ProviderError::Http {
                provider,
                message: format!("response body exceeded {MAX_RESPONSE_BYTES} bytes"),
            });
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|err| ProviderError::Parse {
        provider,
        message: format!("invalid UTF-8 response: {err}"),
    })
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    async fn spawn_one_shot_server(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(&response).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn get_text_rejects_oversized_response_body() {
        let client = http_client().unwrap();
        let big = vec![b'A'; MAX_RESPONSE_BYTES + 64];
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            big.len()
        )
        .into_bytes();
        raw.extend_from_slice(&big);
        let url = spawn_one_shot_server(raw).await;

        let err = get_text(&client, "test", &url).await.unwrap_err();
        assert!(
            matches!(err, ProviderError::Http { ref message, .. } if message.contains("exceeded")),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test]
    async fn http_client_rejects_more_than_max_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..=MAX_REDIRECTS {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                }
            }
        });
        let client = http_client().unwrap();
        let err = get_text(&client, "test", &format!("http://{addr}/start"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProviderError::Http { .. }),
            "unexpected error: {err:?}"
        );
    }
}
