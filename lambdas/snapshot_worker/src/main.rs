//! AWS Lambda entrypoint for `snapshot_worker` (SQS EventBridge rebuilds + scheduled sweeps).

use std::sync::Arc;

use chrono::Utc;
use lambda_runtime::{Error, LambdaEvent, service_fn};
use serde_json::Value;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::DsqlAccountSnapshotRepository,
};
use snapshot_worker::{WorkerDeps, WorkerOutput, handle_payload};

const EVENT_SOURCE: &str = "familyledger.snapshot_worker";

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let snapshot_repo = Arc::new(DsqlAccountSnapshotRepository::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let deps = Arc::new(WorkerDeps {
        snapshot_repo: Arc::clone(&snapshot_repo),
        maintenance_reader: snapshot_repo,
        publisher,
    });

    lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| {
        let deps = Arc::clone(&deps);
        async move { run_invocation(&deps, event.payload).await }
    }))
    .await
}

async fn run_invocation(
    deps: &WorkerDeps<
        DsqlAccountSnapshotRepository,
        DsqlAccountSnapshotRepository,
        EventBridgePublisher,
    >,
    payload: Value,
) -> Result<WorkerOutput, Error> {
    handle_payload(deps, payload, Utc::now())
        .await
        .map_err(Into::into)
}
