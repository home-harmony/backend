//! Axum router wiring for `accounts_service`.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        ACCESS_ACCOUNTS_POLICY, FamilyAuthState, RouteAccessPolicy, family_auth_middleware,
        lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    accounts::{AccountSnapshotRepository, PaymentAccountRepository},
    family::MembershipReader,
    shared_kernel::{EventPublisher, FamilyMemberCapability},
};

use crate::{app_state::AppState, handlers};

/// Builds the `accounts_service` Axum [`Router`] for all Payment Accounts endpoints.
pub fn build_router<R, S, M, P>(state: AppState<R, S, M, P>) -> Router
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_collection_routes(Router::new(), &state);
    let router = add_item_routes(router, &state);
    add_snapshot_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

fn add_collection_routes<R, S, M, P>(
    router: Router<AppState<R, S, M, P>>,
    state: &AppState<R, S, M, P>,
) -> Router<AppState<R, S, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/accounts",
            with_family_auth(
                state,
                ACCESS_ACCOUNTS_POLICY,
                get(handlers::get_accounts::<R, S, M, P>),
            ),
        )
        .route(
            "/accounts",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::ManageOwnAccounts),
                post(handlers::post_accounts::<R, S, M, P>),
            ),
        )
}

fn add_item_routes<R, S, M, P>(
    router: Router<AppState<R, S, M, P>>,
    state: &AppState<R, S, M, P>,
) -> Router<AppState<R, S, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let get_route = with_family_auth(
        state,
        ACCESS_ACCOUNTS_POLICY,
        get(handlers::get_account::<R, S, M, P>),
    );
    let put_route = with_family_auth(
        state,
        RouteAccessPolicy::Require(FamilyMemberCapability::ManageOwnAccounts),
        put(handlers::put_account::<R, S, M, P>),
    );
    let delete_route = with_family_auth(
        state,
        RouteAccessPolicy::Require(FamilyMemberCapability::ManageOwnAccounts),
        delete(handlers::delete_account::<R, S, M, P>),
    );
    router
        .route("/accounts/{id}", get_route)
        .route("/accounts/{id}", put_route)
        .route("/accounts/{id}", delete_route)
}

fn add_snapshot_routes<R, S, M, P>(
    router: Router<AppState<R, S, M, P>>,
    state: &AppState<R, S, M, P>,
) -> Router<AppState<R, S, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    router.route(
        "/accounts/{id}/snapshots",
        with_family_auth(
            state,
            ACCESS_ACCOUNTS_POLICY,
            get(handlers::get_account_snapshots::<R, S, M, P>),
        ),
    )
}

fn with_family_auth<R, S, M, P>(
    state: &AppState<R, S, M, P>,
    policy: RouteAccessPolicy,
    method_router: MethodRouter<AppState<R, S, M, P>>,
) -> MethodRouter<AppState<R, S, M, P>>
where
    R: Send + Sync + 'static,
    S: Send + Sync + 'static,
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
