//! Axum router wiring for `budget_service` (`/budget/{year}/{month}*`).
//!
//! Every route's entry policy is read from [`api::auth::BUDGET_ROUTE_POLICIES`] (`BG-29..31`), so
//! the router and the documented policy table cannot drift; a route missing from the table fails
//! closed.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, get, post, put},
};

use api::{
    auth::{
        BUDGET_ROUTE_POLICIES, FamilyAuthState, RouteAccessPolicy, RouteScope,
        family_auth_middleware, lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    budget::{BudgetLoanReader, BudgetRepository, MonthlySpendingReader},
    debt::LinkedObligationsReader,
    family::MembershipReader,
    ledger::{CategoryRepository, ExchangeRateReader, FamilyCurrencyReader},
    recurring::RecurringPaymentRepository,
    shared_kernel::EventPublisher,
};

use crate::{app_state::AppState, handlers};

/// Fail-closed policy for a `(method, path)` absent from the table: nobody satisfies it.
const DENY_ALL_POLICY: RouteAccessPolicy = RouteAccessPolicy::AnyOf(&[]);

/// Builds the `budget_service` Axum [`Router`].
pub fn build_router<B, R, C, E, M, P, S, L, O>(state: AppState<B, R, C, E, M, P, S, L, O>) -> Router
where
    B: BudgetRepository + 'static,
    R: RecurringPaymentRepository + 'static,
    C: CategoryRepository + 'static,
    E: ExchangeRateReader + 'static,
    M: MembershipReader + FamilyCurrencyReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
    S: MonthlySpendingReader + 'static,
    L: BudgetLoanReader + 'static,
    O: LinkedObligationsReader + 'static,
{
    let base = "/budget/{year}/{month}";
    let router = family_route(
        Router::new(),
        &state,
        ("POST", base),
        post(handlers::post_create_draft::<B, R, C, E, M, P, S, L, O>),
    );
    let router = family_route(
        router,
        &state,
        ("GET", base),
        get(handlers::get_budget::<B, R, C, E, M, P, S, L, O>),
    );
    let router = family_route(
        router,
        &state,
        ("PUT", "/budget/{year}/{month}/envelopes"),
        put(handlers::put_envelopes::<B, R, C, E, M, P, S, L, O>),
    );
    family_route(
        router,
        &state,
        ("POST", "/budget/{year}/{month}/approve"),
        post(handlers::post_approve::<B, R, C, E, M, P, S, L, O>),
    )
    .layer(middleware::from_fn(lambda_identity_middleware))
    .layer(nosniff_layer())
    .layer(no_store_cache_layer())
    .with_state(state)
}

/// Looks up the entry policy for `(method, path)` in [`BUDGET_ROUTE_POLICIES`].
pub(crate) fn budget_route_policy(method: &str, path: &str) -> RouteAccessPolicy {
    BUDGET_ROUTE_POLICIES
        .iter()
        .find(|row| row.method == method && row.path == path)
        .and_then(|row| match row.scope {
            RouteScope::FamilyScoped { policy } => Some(policy),
            RouteScope::IdentityOnly => None,
        })
        .unwrap_or(DENY_ALL_POLICY)
}

#[allow(clippy::type_complexity)]
fn family_route<B, R, C, E, M, P, S, L, O>(
    router: Router<AppState<B, R, C, E, M, P, S, L, O>>,
    state: &AppState<B, R, C, E, M, P, S, L, O>,
    route: (&'static str, &'static str),
    method_router: MethodRouter<AppState<B, R, C, E, M, P, S, L, O>>,
) -> Router<AppState<B, R, C, E, M, P, S, L, O>>
where
    B: Send + Sync + 'static,
    R: Send + Sync + 'static,
    C: Send + Sync + 'static,
    E: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
    S: Send + Sync + 'static,
    L: Send + Sync + 'static,
    O: Send + Sync + 'static,
{
    let auth_state = FamilyAuthState {
        membership_reader: Arc::clone(&state.membership_reader),
        policy: budget_route_policy(route.0, route.1),
    };
    router.route(
        route.1,
        method_router.route_layer(middleware::from_fn_with_state(
            auth_state,
            family_auth_middleware::<M>,
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::shared_kernel::{FamilyActor, MemberId, Role};

    #[test]
    fn route_missing_from_table_fails_closed_even_for_owner() {
        let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
        assert!(!budget_route_policy("DELETE", "/budget/{year}/{month}").is_satisfied_by(owner));
    }

    #[test]
    fn all_four_budget_routes_resolve_from_policy_table() {
        let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
        for (method, path) in [
            ("POST", "/budget/{year}/{month}"),
            ("GET", "/budget/{year}/{month}"),
            ("PUT", "/budget/{year}/{month}/envelopes"),
            ("POST", "/budget/{year}/{month}/approve"),
        ] {
            assert!(
                budget_route_policy(method, path).is_satisfied_by(owner),
                "{method} {path}"
            );
        }
    }
}
