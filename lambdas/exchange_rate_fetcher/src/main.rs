//! AWS Lambda entrypoint for `exchange_rate_fetcher` (daily EventBridge Scheduler target).

use chrono::Utc;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde_json::{Value, json};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use exchange_rate_fetcher::{emit_failed_fetch, fetch_and_store, validate_https_base_url};
use infrastructure::{
    db::pool::create_service_pool,
    exchange_rates::{
        BnmProvider, DEFAULT_BNM_BASE_URL, DEFAULT_FRANKFURTER_BASE_URL, FrankfurterProvider,
        http_client,
    },
    repositories::DsqlExchangeRateRepository,
};

struct Ports {
    repo: DsqlExchangeRateRepository,
    bnm: BnmProvider,
    ecb: FrankfurterProvider,
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let client = http_client()?;
    let ports = Ports {
        repo: DsqlExchangeRateRepository::new(pool),
        bnm: BnmProvider::new(
            client.clone(),
            env_or("EXCHANGE_RATE_BNM_BASE_URL", DEFAULT_BNM_BASE_URL)?,
        ),
        ecb: FrankfurterProvider::new(
            client,
            env_or(
                "EXCHANGE_RATE_FRANKFURTER_BASE_URL",
                DEFAULT_FRANKFURTER_BASE_URL,
            )?,
        ),
    };

    run(service_fn(|event: LambdaEvent<Value>| {
        invoke(&ports, event)
    }))
    .await
}

async fn invoke(ports: &Ports, _event: LambdaEvent<Value>) -> Result<Value, Error> {
    let today = Utc::now().date_naive();
    let report = fetch_and_store(
        &ports.repo,
        &ports.bnm,
        &ports.ecb,
        today,
        emit_failed_fetch,
    )
    .await?;
    Ok(json!({
        "bnm_inserted": report.bnm_inserted,
        "ecb_inserted": report.ecb_inserted,
    }))
}

fn env_or(name: &str, default: &str) -> Result<String, Error> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(validate_https_base_url(name, &value)?),
        _ => Ok(default.to_owned()),
    }
}
