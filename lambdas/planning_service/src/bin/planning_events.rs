//! AWS Lambda entrypoint for the `planning_events` consumer and reconciliation sweep.

use chrono::Utc;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde_json::Value;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use infrastructure::{
    db::pool::create_service_pool, events::EventBridgePublisher,
    repositories::DsqlSavingsGoalRepository,
};
use planning_service::events::{Ports, handle, parse_input};

const EVENT_SOURCE: &str = "familyledger.planning_events";

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let planning = DsqlSavingsGoalRepository::new(pool);
    let publisher = EventBridgePublisher::from_env(EVENT_SOURCE).await?;
    let ports = Ports {
        planning: &planning,
        publisher: &publisher,
    };

    run(service_fn(|event: LambdaEvent<Value>| {
        invoke(&ports, event)
    }))
    .await
}

async fn invoke(
    ports: &Ports<'_, DsqlSavingsGoalRepository, EventBridgePublisher>,
    event: LambdaEvent<Value>,
) -> Result<Value, Error> {
    let input = parse_input(event.payload)?;
    Ok(handle(ports, input, Utc::now()).await?)
}
