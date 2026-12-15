//! AWS Lambda entrypoint for `budget_service` (Budget & Limits context, `S6-P0-2`, ADR-0013).

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use api::auth::strip_apigw_stage_prefix;
use budget_service::{AppState, build_router};
use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{
        DsqlBudgetRepository, DsqlCategoryRepository, DsqlExchangeRateRepository,
        DsqlFamilyRepository, DsqlRecurringPaymentRepository,
    },
};

const EVENT_SOURCE: &str = "familyledger.budget_service";

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let budget_repo = Arc::new(DsqlBudgetRepository::new(pool.clone()));
    let recurring_repo = Arc::new(DsqlRecurringPaymentRepository::new(pool.clone()));
    let category_repo = Arc::new(DsqlCategoryRepository::new(pool.clone()));
    let rate_reader = Arc::new(DsqlExchangeRateRepository::new(pool.clone()));
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(build_router(AppState::new(
            budget_repo,
            recurring_repo,
            category_repo,
            rate_reader,
            membership_reader,
            publisher,
        )));

    lambda_http::run(app).await
}
