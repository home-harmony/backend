//! AWS Lambda entrypoint for `debt_planner_service`.

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use api::auth::strip_apigw_stage_prefix;
use debt_planner_service::{AppState, build_router};
use infrastructure::{
    db::pool::create_service_pool,
    events::EventBridgePublisher,
    repositories::{
        DsqlExchangeRateRepository, DsqlFamilyRepository, DsqlLinkedObligationsReader,
        DsqlLoanKindRepository, DsqlLoanRepository, DsqlSurplusReader,
    },
};

const EVENT_SOURCE: &str = "familyledger.debt_planner_service";

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let loan_kind_repo = Arc::new(DsqlLoanKindRepository::new(pool.clone()));
    let loan_repo = Arc::new(DsqlLoanRepository::new(pool.clone()));
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool.clone()));
    let rate_reader = Arc::new(DsqlExchangeRateRepository::new(pool.clone()));
    let obligations_reader = Arc::new(DsqlLinkedObligationsReader::new(pool.clone()));
    let surplus_reader = Arc::new(DsqlSurplusReader::new(pool));
    let publisher = Arc::new(EventBridgePublisher::from_env(EVENT_SOURCE).await?);
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(build_router(AppState::new(
            loan_kind_repo,
            loan_repo,
            membership_reader,
            rate_reader,
            obligations_reader,
            surplus_reader,
            publisher,
        )));

    lambda_http::run(app).await
}
