//! Axum router wiring for `ledger_service`.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        ACCESS_LEDGER_POLICY, FamilyAuthState, RECORD_TRANSACTIONS_POLICY, RouteAccessPolicy,
        family_auth_middleware, lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    family::MembershipReader,
    fx::ExchangeRateRepository,
    ledger::{CategoryRepository, ExchangeRateReader, FamilyCurrencyReader, TransactionRepository},
    shared_kernel::{EventPublisher, FamilyMemberCapability},
};

use crate::{app_state::AppState, handlers};

/// Builds the `ledger_service` Axum [`Router`] for Category and Transaction endpoints.
pub fn build_router<C, T, M, E, P>(state: AppState<C, T, M, E, P>) -> Router
where
    C: CategoryRepository + Send + Sync + 'static,
    T: TransactionRepository + Send + Sync + 'static,
    M: MembershipReader + FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + ExchangeRateRepository + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_category_collection_routes(Router::new(), &state);
    let router = add_category_item_routes(router, &state);
    let router = add_transaction_collection_routes(router, &state);
    // `FX-07`: official rates are open to every family member.
    let router = router.route(
        "/exchange-rates",
        with_family_auth(
            &state,
            RouteAccessPolicy::Require(FamilyMemberCapability::ViewFamilyWorkspace),
            get(handlers::get_exchange_rate::<C, T, M, E, P>),
        ),
    );
    add_transaction_item_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

fn add_category_collection_routes<C, T, M, E, P>(
    router: Router<AppState<C, T, M, E, P>>,
    state: &AppState<C, T, M, E, P>,
) -> Router<AppState<C, T, M, E, P>>
where
    C: CategoryRepository + Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/categories",
            with_family_auth(
                state,
                ACCESS_LEDGER_POLICY,
                get(handlers::get_categories::<C, T, M, E, P>),
            ),
        )
        .route(
            "/categories",
            with_family_auth(
                state,
                RouteAccessPolicy::Require(FamilyMemberCapability::RecordAnyTransaction),
                post(handlers::post_categories::<C, T, M, E, P>),
            ),
        )
}

fn add_category_item_routes<C, T, M, E, P>(
    router: Router<AppState<C, T, M, E, P>>,
    state: &AppState<C, T, M, E, P>,
) -> Router<AppState<C, T, M, E, P>>
where
    C: CategoryRepository + Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let mutate_action = RouteAccessPolicy::Require(FamilyMemberCapability::RecordAnyTransaction);
    router
        .route(
            "/categories/{id}",
            with_family_auth(
                state,
                mutate_action,
                put(handlers::put_category::<C, T, M, E, P>),
            ),
        )
        .route(
            "/categories/{id}",
            with_family_auth(
                state,
                mutate_action,
                delete(handlers::delete_category::<C, T, M, E, P>),
            ),
        )
}

fn add_transaction_collection_routes<C, T, M, E, P>(
    router: Router<AppState<C, T, M, E, P>>,
    state: &AppState<C, T, M, E, P>,
) -> Router<AppState<C, T, M, E, P>>
where
    C: Send + Sync + 'static,
    T: TransactionRepository + Send + Sync + 'static,
    M: MembershipReader + FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/transactions",
            with_family_auth(
                state,
                ACCESS_LEDGER_POLICY,
                get(handlers::get_transactions::<C, T, M, E, P>),
            ),
        )
        .route(
            "/transactions",
            with_family_auth(
                state,
                RECORD_TRANSACTIONS_POLICY,
                post(handlers::post_transactions::<C, T, M, E, P>),
            ),
        )
}

fn add_transaction_item_routes<C, T, M, E, P>(
    router: Router<AppState<C, T, M, E, P>>,
    state: &AppState<C, T, M, E, P>,
) -> Router<AppState<C, T, M, E, P>>
where
    C: Send + Sync + 'static,
    T: TransactionRepository + Send + Sync + 'static,
    M: MembershipReader + FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    router
        .route(
            "/transactions/{id}",
            put(handlers::put_transaction_not_allowed),
        )
        .route(
            "/transactions/{id}",
            with_family_auth(
                state,
                RECORD_TRANSACTIONS_POLICY,
                delete(handlers::delete_transaction::<C, T, M, E, P>),
            ),
        )
        .route(
            "/transactions/{id}/amend",
            with_family_auth(
                state,
                RECORD_TRANSACTIONS_POLICY,
                post(handlers::post_amend_transaction::<C, T, M, E, P>),
            ),
        )
}

fn with_family_auth<C, T, M, E, P>(
    state: &AppState<C, T, M, E, P>,
    policy: RouteAccessPolicy,
    method_router: MethodRouter<AppState<C, T, M, E, P>>,
) -> MethodRouter<AppState<C, T, M, E, P>>
where
    C: Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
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
