//! AWS Lambda entrypoint for `ledger_service`.

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use api::auth::strip_apigw_stage_prefix;
use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{
        DsqlCategoryRepository, DsqlExchangeRateRepository, DsqlFamilyRepository,
        DsqlTransactionRepository,
    },
};
use ledger_service::{AppState, build_router};

const EVENT_SOURCE: &str = "familyledger.ledger_service";

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let category_repo = Arc::new(DsqlCategoryRepository::new(pool.clone()));
    let tx_repo = Arc::new(DsqlTransactionRepository::new(pool.clone()));
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool.clone()));
    let rate_reader = Arc::new(DsqlExchangeRateRepository::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(build_router(AppState::new(
            category_repo,
            tx_repo,
            membership_reader,
            rate_reader,
            publisher,
        )));

    lambda_http::run(app).await
}
