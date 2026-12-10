//! AWS Lambda entrypoint for the `ledger_events` SQS consumer.

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::Utc;
use lambda_runtime::{Error, LambdaEvent, run, service_fn};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use infrastructure::{
    db::pool::create_service_pool, events::EventBridgePublisher,
    repositories::DsqlTransactionRepository,
};
use ledger_service::events::handle_sqs_batch;

const EVENT_SOURCE: &str = "familyledger.ledger_events";

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let transactions = DsqlTransactionRepository::new(pool);
    let publisher = EventBridgePublisher::from_env(EVENT_SOURCE).await?;

    run(service_fn(|event: LambdaEvent<SqsEvent>| {
        invoke(&transactions, &publisher, event)
    }))
    .await
}

async fn invoke(
    transactions: &DsqlTransactionRepository,
    publisher: &EventBridgePublisher,
    event: LambdaEvent<SqsEvent>,
) -> Result<SqsBatchResponse, Error> {
    Ok(handle_sqs_batch(transactions, publisher, &event.payload, Utc::now()).await)
}
