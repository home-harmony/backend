//! Placeholder router for a service whose routes are declared but not built yet (Sprint 6 B0).
//!
//! Every row of a `*_ROUTE_POLICIES` table is mounted behind the real identity and family
//! authorization middleware, so the route-policy table is enforced from the first deploy.
//! An authorized caller gets `501 NOT_IMPLEMENTED` until a later slice replaces the handler.

use std::sync::Arc;

use axum::{
    Router,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodFilter, on},
};

use domain::family::MembershipReader;

use crate::{
    auth::{
        FamilyAuthState, RoutePolicy, RouteScope, family_auth_middleware,
        lambda_identity_middleware,
    },
    errors::ApiError,
    response::{no_store_cache_layer, nosniff_layer},
};

/// Builds a router that mounts every row of `policies` and answers `501 NOT_IMPLEMENTED`.
///
/// # Panics
///
/// Panics at startup if a row's method is not one of `GET`, `POST`, `PUT`, `DELETE`, or if a
/// row is identity-only: skeleton services serve family-scoped routes only.
pub fn not_implemented_router<M>(
    policies: &'static [RoutePolicy],
    membership_reader: Arc<M>,
) -> Router
where
    M: MembershipReader + Send + Sync + 'static,
{
    let mut router = Router::new();
    for row in policies {
        let RouteScope::FamilyScoped { policy } = row.scope else {
            panic!(
                "skeleton route {} {} must be family-scoped",
                row.method, row.path
            );
        };
        let auth_state = FamilyAuthState {
            membership_reader: Arc::clone(&membership_reader),
            policy,
        };
        let method_router = on(method_filter(row.method), not_implemented).route_layer(
            middleware::from_fn_with_state(auth_state, family_auth_middleware::<M>),
        );
        router = router.route(row.path, method_router);
    }
    router
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
}

fn method_filter(method: &str) -> MethodFilter {
    match method {
        "GET" => MethodFilter::GET,
        "POST" => MethodFilter::POST,
        "PUT" => MethodFilter::PUT,
        "DELETE" => MethodFilter::DELETE,
        other => panic!("unsupported skeleton route method {other}"),
    }
}

async fn not_implemented() -> Response {
    ApiError::problem(
        StatusCode::NOT_IMPLEMENTED,
        "NOT_IMPLEMENTED",
        "This endpoint is declared but not built yet",
    )
    .into_response()
}
