//! AWS Lambda entrypoint for `snapshot_worker`.

use chrono::Utc;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use serde_json::Value;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{DsqlAccountSnapshotRepository, DsqlPaymentAccountRepository},
};
use snapshot_worker::{Ports, handle, parse_input};

const EVENT_SOURCE: &str = "familyledger.snapshot_worker";

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let accounts = DsqlPaymentAccountRepository::new(pool.clone());
    let snapshots = DsqlAccountSnapshotRepository::new(pool);
    let publisher = EventBridgePublisher::from_env(EVENT_SOURCE).await?;
    let ports = Ports {
        accounts: &accounts,
        snapshots: &snapshots,
        publisher: &publisher,
    };

    run(service_fn(|event: LambdaEvent<Value>| {
        invoke(&ports, event)
    }))
    .await
}

async fn invoke(
    ports: &Ports<
        '_,
        DsqlPaymentAccountRepository,
        DsqlAccountSnapshotRepository,
        EventBridgePublisher,
    >,
    event: LambdaEvent<Value>,
) -> Result<Value, Error> {
    let input = parse_input(event.payload)?;
    Ok(handle(ports, input, Utc::now()).await?)
}
