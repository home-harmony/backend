//! Axum router wiring for `accounts_service`.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{FamilyAuthState, family_auth_middleware, lambda_identity_middleware},
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    ports::{
        AccountLedgerDeltaReader, AccountSnapshotRepository, EventPublisher, MembershipReader,
        PaymentAccountRepository,
    },
    value_objects::{DomainAction, Permission},
};

use crate::{app_state::AppState, handlers};

/// Builds the `accounts_service` Axum [`Router`] for all Payment Accounts endpoints.
pub fn build_router<R, S, L, M, P>(state: AppState<R, S, L, M, P>) -> Router
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: AccountLedgerDeltaReader + Send + Sync + 'static,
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

fn add_collection_routes<R, S, L, M, P>(
    router: Router<AppState<R, S, L, M, P>>,
    state: &AppState<R, S, L, M, P>,
) -> Router<AppState<R, S, L, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: AccountLedgerDeltaReader + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/accounts",
            with_family_auth(
                state,
                DomainAction::AccessAccounts,
                get(handlers::get_accounts::<R, S, L, M, P>),
            ),
        )
        .route(
            "/accounts",
            with_family_auth(
                state,
                DomainAction::Permission(Permission::ManageOwnAccounts),
                post(handlers::post_accounts::<R, S, L, M, P>),
            ),
        )
}

fn add_item_routes<R, S, L, M, P>(
    router: Router<AppState<R, S, L, M, P>>,
    state: &AppState<R, S, L, M, P>,
) -> Router<AppState<R, S, L, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: AccountLedgerDeltaReader + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let get_route = with_family_auth(
        state,
        DomainAction::AccessAccounts,
        get(handlers::get_account::<R, S, L, M, P>),
    );
    let put_route = with_family_auth(
        state,
        DomainAction::Permission(Permission::ManageOwnAccounts),
        put(handlers::put_account::<R, S, L, M, P>),
    );
    let delete_route = with_family_auth(
        state,
        DomainAction::Permission(Permission::ManageOwnAccounts),
        delete(handlers::delete_account::<R, S, L, M, P>),
    );
    router
        .route("/accounts/{id}", get_route)
        .route("/accounts/{id}", put_route)
        .route("/accounts/{id}", delete_route)
}

fn add_snapshot_routes<R, S, L, M, P>(
    router: Router<AppState<R, S, L, M, P>>,
    state: &AppState<R, S, L, M, P>,
) -> Router<AppState<R, S, L, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    router.route(
        "/accounts/{id}/snapshots",
        with_family_auth(
            state,
            DomainAction::AccessAccounts,
            get(handlers::get_account_snapshots::<R, S, L, M, P>),
        ),
    )
}

fn with_family_auth<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    required_action: DomainAction,
    method_router: MethodRouter<AppState<R, S, L, M, P>>,
) -> MethodRouter<AppState<R, S, L, M, P>>
where
    R: Send + Sync + 'static,
    S: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let auth_state = FamilyAuthState {
        membership_reader: Arc::clone(&state.membership_reader),
        required_action,
    };
    method_router.route_layer(middleware::from_fn_with_state(
        auth_state,
        family_auth_middleware::<M>,
    ))
}
