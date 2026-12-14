//! AWS Lambda entrypoint for `recurring_service` (Recurring Payments context, `S6-P0-2`).
//!
//! Sprint 6 B0 skeleton: every route of [`api::auth::RECURRING_ROUTE_POLICIES`] is mounted behind
//! the real authorization middleware and answers `501 NOT_IMPLEMENTED`; slices B1–B2 build them.

use std::sync::Arc;

use tower::ServiceBuilder;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use api::{
    auth::{RECURRING_ROUTE_POLICIES, strip_apigw_stage_prefix},
    skeleton::not_implemented_router,
};
use infrastructure::{db::pool::create_service_pool, repositories::DsqlFamilyRepository};

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with(fmt::layer().json())
        .init();

    let pool = create_service_pool().await?;
    let membership_reader = Arc::new(DsqlFamilyRepository::new(pool));
    let app = ServiceBuilder::new()
        .map_request(strip_apigw_stage_prefix)
        .service(not_implemented_router(
            RECURRING_ROUTE_POLICIES,
            membership_reader,
        ));

    lambda_http::run(app).await
}
