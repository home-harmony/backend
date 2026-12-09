//! Axum router wiring for `debt_planner_service` (`/loan-kinds*`, `/loans*`).

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        FamilyAuthState, RECORD_LOAN_PAYMENT_POLICY, RouteAccessPolicy, family_auth_middleware,
        lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    debt::{LoanKindRepository, LoanRepository},
    family::MembershipReader,
    shared_kernel::{EventPublisher, FamilyMemberCapability},
};

use crate::{app_state::AppState, handlers};

/// Builds the `debt_planner_service` Axum [`Router`] for Loan Kinds and Loans endpoints.
pub fn build_router<K, L, M, P>(state: AppState<K, L, M, P>) -> Router
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_loan_kind_collection_routes(Router::new(), &state);
    let router = add_loan_kind_item_routes(router, &state);
    let router = add_loan_collection_routes(router, &state);
    let router = add_loan_item_routes(router, &state);
    add_loan_payment_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

fn add_loan_kind_collection_routes<K, L, M, P>(
    router: Router<AppState<K, L, M, P>>,
    state: &AppState<K, L, M, P>,
) -> Router<AppState<K, L, M, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loan-kinds",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ViewLoans),
                get(handlers::get_loan_kinds::<K, L, M, P>),
            ),
        )
        .route(
            "/loan-kinds",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                post(handlers::post_loan_kinds::<K, L, M, P>),
            ),
        )
}

fn add_loan_kind_item_routes<K, L, M, P>(
    router: Router<AppState<K, L, M, P>>,
    state: &AppState<K, L, M, P>,
) -> Router<AppState<K, L, M, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loan-kinds/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                put(handlers::put_loan_kind::<K, L, M, P>),
            ),
        )
        .route(
            "/loan-kinds/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                delete(handlers::delete_loan_kind::<K, L, M, P>),
            ),
        )
}

fn add_loan_collection_routes<K, L, M, P>(
    router: Router<AppState<K, L, M, P>>,
    state: &AppState<K, L, M, P>,
) -> Router<AppState<K, L, M, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loans",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ViewLoans),
                get(handlers::get_loans::<K, L, M, P>),
            ),
        )
        .route(
            "/loans",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                post(handlers::post_loans::<K, L, M, P>),
            ),
        )
}

fn add_loan_item_routes<K, L, M, P>(
    router: Router<AppState<K, L, M, P>>,
    state: &AppState<K, L, M, P>,
) -> Router<AppState<K, L, M, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loans/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ViewLoans),
                get(handlers::get_loan::<K, L, M, P>),
            ),
        )
        .route(
            "/loans/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                put(handlers::put_loan::<K, L, M, P>),
            ),
        )
        .route(
            "/loans/{id}",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans),
                delete(handlers::delete_loan::<K, L, M, P>),
            ),
        )
}

fn add_loan_payment_routes<K, L, M, P>(
    router: Router<AppState<K, L, M, P>>,
    state: &AppState<K, L, M, P>,
) -> Router<AppState<K, L, M, P>>
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/loans/{id}/payments",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ViewLoans),
                get(handlers::get_loan_payments::<K, L, M, P>),
            ),
        )
        .route(
            "/loans/{id}/payments",
            with_family_auth(
                state,
                RECORD_LOAN_PAYMENT_POLICY,
                post(handlers::post_loan_payment::<K, L, M, P>),
            ),
        )
}

fn with_family_auth<K, L, M, P>(
    state: &AppState<K, L, M, P>,
    policy: RouteAccessPolicy,
    method_router: MethodRouter<AppState<K, L, M, P>>,
) -> MethodRouter<AppState<K, L, M, P>>
where
    K: Send + Sync + 'static,
    L: Send + Sync + 'static,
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
