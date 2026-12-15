//! FamilyLedger exchange-rate fetcher (ADR-0016 and its amendment 2026-12-10, `FX-06`).
//!
//! Triggered once a day by EventBridge Scheduler (see `infrastructure/sam/services-template.yaml`).
//! Each run fetches both providers independently and stores what each returns with the
//! insert-only [`ExchangeRateRepository::store_all`], so a second run on the same day stores
//! nothing. If either provider (or its store) fails, the other provider's rows are still kept,
//! a `FailedRateFetches` metric is emitted with the provider's name, and the run returns `Err`
//! so the scheduler's retry, DLQ and alarm take over. Nothing here sits on the transaction
//! recording path: a failed fetch only leaves the stored rates a day older.

use chrono::NaiveDate;
use serde_json::json;

use domain::{
    errors::DomainError,
    fx::{ExchangeRateRepository, RateProvider},
};
use infrastructure::exchange_rates::ExchangeRateProvider;

/// CloudWatch namespace of the fetcher's metrics.
pub const METRIC_NAMESPACE: &str = "FamilyLedger/ExchangeRates";
/// Metric emitted once per failed provider, dimension `Provider` = `bnm` / `ecb`.
pub const FAILED_FETCH_METRIC: &str = "FailedRateFetches";

/// Rows stored by one run, per provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchReport {
    pub bnm_inserted: u64,
    pub ecb_inserted: u64,
}

/// Fetches and stores both providers' rates for `today` (`FX-06`).
///
/// `on_failure` is called once per failed provider (the Lambda passes [`emit_failed_fetch`]).
pub async fn fetch_and_store<R, B, E, F>(
    repo: &R,
    bnm: &B,
    ecb: &E,
    today: NaiveDate,
    mut on_failure: F,
) -> Result<FetchReport, DomainError>
where
    R: ExchangeRateRepository,
    B: ExchangeRateProvider,
    E: ExchangeRateProvider,
    F: FnMut(RateProvider),
{
    let bnm_result = fetch_one(repo, bnm, today).await;
    let ecb_result = fetch_one(repo, ecb, today).await;

    let mut report = FetchReport::default();
    let mut failures = Vec::new();
    match bnm_result {
        Ok(inserted) => report.bnm_inserted = inserted,
        Err(message) => failures.push((bnm.provider(), message)),
    }
    match ecb_result {
        Ok(inserted) => report.ecb_inserted = inserted,
        Err(message) => failures.push((ecb.provider(), message)),
    }
    tracing::info!(
        bnm_inserted = report.bnm_inserted,
        ecb_inserted = report.ecb_inserted,
        %today,
        "exchange rate fetch finished"
    );
    if failures.is_empty() {
        return Ok(report);
    }
    for (provider, message) in &failures {
        tracing::error!(provider = provider.as_str(), error = %message, "exchange rate fetch failed");
        on_failure(*provider);
    }
    Err(DomainError::Internal {
        message: failures
            .iter()
            .map(|(provider, message)| format!("{}: {message}", provider.as_str()))
            .collect::<Vec<_>>()
            .join("; "),
    })
}

/// Fetches one provider and stores its rows; the error is a log-ready message.
async fn fetch_one<R, P>(repo: &R, provider: &P, today: NaiveDate) -> Result<u64, String>
where
    R: ExchangeRateRepository,
    P: ExchangeRateProvider,
{
    let rates = provider
        .fetch_rates(today)
        .await
        .map_err(|err| err.to_string())?;
    repo.store_all(&rates).await.map_err(|err| err.to_string())
}

/// Validates an optional provider base URL override to ensure HTTPS with a valid host.
pub fn validate_https_base_url(var_name: &str, raw: &str) -> Result<String, DomainError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(DomainError::Internal {
            message: format!("{var_name} override must use https://"),
        });
    };
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Err(DomainError::Internal {
            message: format!("{var_name} override must contain a valid HTTPS host"),
        });
    }
    Ok(trimmed.to_owned())
}

/// Emits one CloudWatch Embedded Metric Format line: `FailedRateFetches = 1` for `provider`.
#[allow(clippy::print_stdout)]
pub fn emit_failed_fetch(provider: RateProvider) {
    let environment = std::env::var("ENVIRONMENT").unwrap_or_else(|_| "dev".to_owned());
    let line = json!({
        "_aws": {
            "Timestamp": chrono::Utc::now().timestamp_millis(),
            "CloudWatchMetrics": [{
                "Namespace": METRIC_NAMESPACE,
                "Dimensions": [["Environment", "Provider"]],
                "Metrics": [{ "Name": FAILED_FETCH_METRIC, "Unit": "Count" }],
            }],
        },
        "Environment": environment,
        "Provider": provider.as_str(),
        FAILED_FETCH_METRIC: 1,
    });
    println!("{line}");
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::validate_https_base_url;

    #[test]
    fn validate_https_base_url_accepts_https_and_rejects_unsafe_schemes() {
        assert_eq!(
            validate_https_base_url("EXCHANGE_RATE_BNM_BASE_URL", " https://www.bnm.md/ ").unwrap(),
            "https://www.bnm.md"
        );
        assert!(
            validate_https_base_url("EXCHANGE_RATE_BNM_BASE_URL", "http://www.bnm.md").is_err()
        );
        assert!(
            validate_https_base_url("EXCHANGE_RATE_BNM_BASE_URL", "file:///etc/passwd").is_err()
        );
        assert!(validate_https_base_url("EXCHANGE_RATE_BNM_BASE_URL", "https://").is_err());
        assert!(
            validate_https_base_url("EXCHANGE_RATE_BNM_BASE_URL", "https://bad host.example")
                .is_err()
        );
    }
}
