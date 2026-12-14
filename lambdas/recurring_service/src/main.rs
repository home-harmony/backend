//! AWS Lambda entrypoint for `recurring_service` (Recurring Payments context, `S6-P0-2`).

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use api::auth::strip_apigw_stage_prefix;
use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{
        DsqlAccountAccessReader, DsqlCategoryRepository, DsqlFamilyRepository, DsqlLoanLinkReader,
        DsqlRecurringPaymentRepository,
    },
};
use recurring_service::{AppState, build_router};

const EVENT_SOURCE: &str = "familyledger.recurring_service";

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let recurring_repo = Arc::new(DsqlRecurringPaymentRepository::new(pool.clone()));
    let account_reader = Arc::new(DsqlAccountAccessReader::new(pool.clone()));
    let category_repo = Arc::new(DsqlCategoryRepository::new(pool.clone()));
    let loan_link_reader = Arc::new(DsqlLoanLinkReader::new(pool.clone()));
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(build_router(AppState::new(
            recurring_repo,
            account_reader,
            category_repo,
            loan_link_reader,
            membership_reader,
            publisher,
        )));

    lambda_http::run(app).await
}
