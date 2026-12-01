//! AWS Lambda entrypoint for `accounts_service`.

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use accounts_service::{AppState, build_router};
use api::auth::strip_apigw_stage_prefix;
use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{
        DsqlAccountLedgerDeltaReader, DsqlAccountSnapshotRepository, DsqlFamilyRepository,
        DsqlPaymentAccountRepository,
    },
};

const EVENT_SOURCE: &str = "familyledger.accounts_service";

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let repo = Arc::new(DsqlPaymentAccountRepository::new(pool.clone()));
    let snapshot_repo = Arc::new(DsqlAccountSnapshotRepository::new(pool.clone()));
    let delta_reader = Arc::new(DsqlAccountLedgerDeltaReader::new(pool.clone()));
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(build_router(AppState::new(
            repo,
            snapshot_repo,
            delta_reader,
            membership_reader,
            publisher,
        )));

    lambda_http::run(app).await
}
