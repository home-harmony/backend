//! AWS Lambda entrypoint for `planning_service` (Future Planning context, `SG-01..34`).

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use api::auth::strip_apigw_stage_prefix;
use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{DsqlAccountAccessReader, DsqlFamilyRepository, DsqlSavingsGoalRepository},
};
use planning_service::{AppState, build_router};

const EVENT_SOURCE: &str = "familyledger.planning_service";

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let goal_repo = Arc::new(DsqlSavingsGoalRepository::new(pool.clone()));
    let account_reader = Arc::new(DsqlAccountAccessReader::new(pool.clone()));
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(build_router(AppState::new(
            goal_repo,
            account_reader,
            membership_reader,
            publisher,
        )));

    lambda_http::run(app).await
}
