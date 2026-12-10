//! AWS Lambda entrypoint for the `debt_events` consumer and reconciliation sweep.

use chrono::Utc;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde_json::Value;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use debt_planner_service::events::{Ports, handle, parse_input};
use infrastructure::{
    db::pool::create_service_pool, events::EventBridgePublisher, repositories::DsqlLoanRepository,
};

const EVENT_SOURCE: &str = "familyledger.debt_events";

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let loans = DsqlLoanRepository::new(pool);
    let publisher = EventBridgePublisher::from_env(EVENT_SOURCE).await?;
    let ports = Ports {
        loans: &loans,
        publisher: &publisher,
    };

    run(service_fn(|event: LambdaEvent<Value>| {
        invoke(&ports, event)
    }))
    .await
}

async fn invoke(
    ports: &Ports<'_, DsqlLoanRepository, EventBridgePublisher>,
    event: LambdaEvent<Value>,
) -> Result<Value, Error> {
    let input = parse_input(event.payload)?;
    Ok(handle(ports, input, Utc::now()).await?)
}
