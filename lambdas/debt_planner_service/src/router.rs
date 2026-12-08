//! Axum router wiring for `debt_planner_service` (`/loan-kinds*`).

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        FamilyAuthState, RouteAccessPolicy, family_auth_middleware, lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    debt::LoanKindRepository,
    family::MembershipReader,
    shared_kernel::{EventPublisher, FamilyMemberCapability},
};

use crate::{app_state::AppState, handlers};

/// Builds the `debt_planner_service` Axum [`Router`] for Loan Kinds endpoints.
pub fn build_router<K, M, P>(state: AppState<K, M, P>) -> Router
where
    K: LoanKindRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_loan_kind_collection_routes(Router::new(), &state);
    add_loan_kind_item_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

fn add_loan_kind_collection_routes<K, M, P>(
    router: Router<AppState<K, M, P>>,
    state: &AppState<K, M, P>,
) -> Router<AppState<K, M, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loan-kinds",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ViewLoans),
                get(handlers::get_loan_kinds::<K, M, P>),
            ),
        )
        .route(
            "/loan-kinds",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                post(handlers::post_loan_kinds::<K, M, P>),
            ),
        )
}

fn add_loan_kind_item_routes<K, M, P>(
    router: Router<AppState<K, M, P>>,
    state: &AppState<K, M, P>,
) -> Router<AppState<K, M, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loan-kinds/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                put(handlers::put_loan_kind::<K, M, P>),
            ),
        )
        .route(
            "/loan-kinds/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                delete(handlers::delete_loan_kind::<K, M, P>),
            ),
        )
}

fn with_family_auth<K, M, P>(
    state: &AppState<K, M, P>,
    policy: RouteAccessPolicy,
    method_router: MethodRouter<AppState<K, M, P>>,
) -> MethodRouter<AppState<K, M, P>>
where
    K: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let auth_state = FamilyAuthState {
        membership_reader: Arc::clone(&state.membership_reader),
        policy,
    };
    method_router.route_layer(middleware::from_fn_with_state(
        auth_state,
        family_auth_middleware::<M>,
    ))
}
