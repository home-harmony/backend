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
    ports::{EventPublisher, MembershipReader, PaymentAccountRepository},
    value_objects::{DomainAction, Permission},
};

use crate::{app_state::AppState, handlers};

/// Builds the `accounts_service` Axum [`Router`] for all Payment Accounts endpoints.
pub fn build_router<R, M, P>(state: AppState<R, M, P>) -> Router
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_collection_routes(Router::new(), &state);
    add_item_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

fn add_collection_routes<R, M, P>(
    router: Router<AppState<R, M, P>>,
    state: &AppState<R, M, P>,
) -> Router<AppState<R, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/accounts",
            with_family_auth(
                state,
                DomainAction::AccessAccounts,
                get(handlers::get_accounts::<R, M, P>),
            ),
        )
        .route(
            "/accounts",
            with_family_auth(
                state,
                DomainAction::Permission(Permission::ManageOwnAccounts),
                post(handlers::post_accounts::<R, M, P>),
            ),
        )
}

fn add_item_routes<R, M, P>(
    router: Router<AppState<R, M, P>>,
    state: &AppState<R, M, P>,
) -> Router<AppState<R, M, P>>
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/accounts/{id}",
            with_family_auth(
                state,
                DomainAction::AccessAccounts,
                get(handlers::get_account::<R, M, P>),
            ),
        )
        .route(
            "/accounts/{id}",
            with_family_auth(
                state,
                DomainAction::Permission(Permission::ManageOwnAccounts),
                put(handlers::put_account::<R, M, P>),
            ),
        )
        .route(
            "/accounts/{id}",
            with_family_auth(
                state,
                DomainAction::Permission(Permission::ManageOwnAccounts),
                delete(handlers::delete_account::<R, M, P>),
            ),
        )
}

fn with_family_auth<R, M, P>(
    state: &AppState<R, M, P>,
    required_action: DomainAction,
    method_router: MethodRouter<AppState<R, M, P>>,
) -> MethodRouter<AppState<R, M, P>>
where
    R: Send + Sync + 'static,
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
