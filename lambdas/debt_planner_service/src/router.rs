//! Axum router wiring for `debt_planner_service` (`/loan-kinds*`, `/loans*`).
//!
//! Every route's entry policy is read from [`api::auth::DEBT_ROUTE_POLICIES`], so the router
//! and the documented policy table cannot drift; a route missing from the table fails closed.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        DEBT_ROUTE_POLICIES, FamilyAuthState, RouteAccessPolicy, RouteScope,
        family_auth_middleware, lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    debt::{
        LinkedAccountBalanceReader, LinkedObligationsReader, LoanKindRepository, LoanRepository,
        RepaymentPlanRepository, SurplusReader,
    },
    family::MembershipReader,
    ledger::{ExchangeRateReader, FamilyCurrencyReader},
    shared_kernel::EventPublisher,
};

use crate::{app_state::AppState, handlers};

/// Fail-closed policy for a `(method, path)` absent from the table: nobody satisfies it.
const DENY_ALL_POLICY: RouteAccessPolicy = RouteAccessPolicy::AnyOf(&[]);

/// Builds the `debt_planner_service` Axum [`Router`] for Loan Kinds and Loans endpoints.
pub fn build_router<K, L, M, E, O, S, P>(state: AppState<K, L, M, E, O, S, P>) -> Router
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository
        + LinkedAccountBalanceReader
        + RepaymentPlanRepository
        + Send
        + Sync
        + 'static,
    M: MembershipReader + FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: SurplusReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_loan_kind_routes(Router::new(), &state);
    let router = add_loan_collection_routes(router, &state);
    let router = add_loan_item_routes(router, &state);
    add_loan_payment_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

/// Looks up the entry policy for `(method, path)` in [`DEBT_ROUTE_POLICIES`].
pub(crate) fn debt_route_policy(method: &str, path: &str) -> RouteAccessPolicy {
    DEBT_ROUTE_POLICIES
        .iter()
        .find(|row| row.method == method && row.path == path)
        .and_then(|row| match row.scope {
            RouteScope::FamilyScoped { policy } => Some(policy),
            RouteScope::IdentityOnly => None,
        })
        .unwrap_or(DENY_ALL_POLICY)
}

fn add_loan_kind_routes<K, L, M, E, O, S, P>(
    router: Router<AppState<K, L, M, E, O, S, P>>,
    state: &AppState<K, L, M, E, O, S, P>,
) -> Router<AppState<K, L, M, E, O, S, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let kinds = "/loan-kinds";
    let item = "/loan-kinds/{id}";
    let router = family_route(
        router,
        state,
        ("GET", kinds),
        get(handlers::get_loan_kinds::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", kinds),
        post(handlers::post_loan_kinds::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("PUT", item),
        put(handlers::put_loan_kind::<K, L, M, E, O, S, P>),
    );
    family_route(
        router,
        state,
        ("DELETE", item),
        delete(handlers::delete_loan_kind::<K, L, M, E, O, S, P>),
    )
}

fn add_loan_collection_routes<K, L, M, E, O, S, P>(
    router: Router<AppState<K, L, M, E, O, S, P>>,
    state: &AppState<K, L, M, E, O, S, P>,
) -> Router<AppState<K, L, M, E, O, S, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository
        + LinkedAccountBalanceReader
        + RepaymentPlanRepository
        + Send
        + Sync
        + 'static,
    M: MembershipReader + FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: SurplusReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = family_route(
        router,
        state,
        ("GET", "/loans"),
        get(handlers::get_loans::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", "/loans"),
        post(handlers::post_loans::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", "/loans/repayment-plan/generate"),
        post(handlers::post_generate_repayment_plan::<K, L, M, E, O, S, P>),
    );
    family_route(
        router,
        state,
        ("GET", "/loans/repayment-plan"),
        get(handlers::get_stored_repayment_plan::<K, L, M, E, O, S, P>),
    )
}

fn add_loan_item_routes<K, L, M, E, O, S, P>(
    router: Router<AppState<K, L, M, E, O, S, P>>,
    state: &AppState<K, L, M, E, O, S, P>,
) -> Router<AppState<K, L, M, E, O, S, P>>
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let item = "/loans/{id}";
    let router = family_route(
        router,
        state,
        ("GET", item),
        get(handlers::get_loan::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("PUT", item),
        put(handlers::put_loan::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("DELETE", item),
        delete(handlers::delete_loan::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", "/loans/{id}/link"),
        post(handlers::post_link_loan::<K, L, M, E, O, S, P>),
    );
    family_route(
        router,
        state,
        ("POST", "/loans/{id}/unlink"),
        post(handlers::post_unlink_loan::<K, L, M, E, O, S, P>),
    )
}

fn add_loan_payment_routes<K, L, M, E, O, S, P>(
    router: Router<AppState<K, L, M, E, O, S, P>>,
    state: &AppState<K, L, M, E, O, S, P>,
) -> Router<AppState<K, L, M, E, O, S, P>>
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let payments = "/loans/{id}/payments";
    let router = family_route(
        router,
        state,
        ("GET", payments),
        get(handlers::get_loan_payments::<K, L, M, E, O, S, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", payments),
        post(handlers::post_loan_payment::<K, L, M, E, O, S, P>),
    );
    family_route(
        router,
        state,
        ("POST", "/loans/{id}/payments/{payment_id}/reverse"),
        post(handlers::post_reverse_loan_payment::<K, L, M, E, O, S, P>),
    )
}

/// Adds one family-scoped route whose policy comes from [`DEBT_ROUTE_POLICIES`].
fn family_route<K, L, M, E, O, S, P>(
    router: Router<AppState<K, L, M, E, O, S, P>>,
    state: &AppState<K, L, M, E, O, S, P>,
    (method, path): (&'static str, &'static str),
    method_router: MethodRouter<AppState<K, L, M, E, O, S, P>>,
) -> Router<AppState<K, L, M, E, O, S, P>>
where
    K: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let auth_state = FamilyAuthState {
        membership_reader: Arc::clone(&state.membership_reader),
        policy: debt_route_policy(method, path),
    };
    router.route(
        path,
        method_router.route_layer(middleware::from_fn_with_state(
            auth_state,
            family_auth_middleware::<M>,
        )),
    )
}

#[cfg(test)]
mod tests {
    use api::auth::RECORD_LOAN_PAYMENT_POLICY;
    use domain::shared_kernel::{FamilyActor, FamilyMemberCapability, MemberId, Role};

    use super::*;

    #[test]
    fn router_policies_are_read_from_debt_route_policies_table() {
        for row in DEBT_ROUTE_POLICIES {
            let RouteScope::FamilyScoped { policy } = row.scope else {
                panic!(
                    "debt route {} {} must be family-scoped",
                    row.method, row.path
                );
            };
            assert_eq!(debt_route_policy(row.method, row.path), policy);
        }
        assert_eq!(
            debt_route_policy("POST", "/loans/{id}/payments"),
            RECORD_LOAN_PAYMENT_POLICY
        );
        assert_eq!(
            debt_route_policy("PUT", "/loans/{id}"),
            RouteAccessPolicy::Require(FamilyMemberCapability::ManageLoans)
        );
    }

    #[test]
    fn route_missing_from_table_fails_closed_even_for_owner() {
        let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
        let policy = debt_route_policy("PATCH", "/loans/{id}");
        assert_eq!(policy, DENY_ALL_POLICY);
        assert!(!policy.is_satisfied_by(owner));
    }
}
