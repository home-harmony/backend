//! Axum router wiring for `recurring_service` (`/recurring*`).
//!
//! Every route's entry policy is read from [`api::auth::RECURRING_ROUTE_POLICIES`] (`RC-32`), so
//! the router and the documented policy table cannot drift; a route missing from the table fails
//! closed.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        FamilyAuthState, RECURRING_ROUTE_POLICIES, RouteAccessPolicy, RouteScope,
        family_auth_middleware, lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    family::MembershipReader,
    ledger::{AccountAccessReader, CategoryRepository},
    recurring::{LoanLinkReader, RecurringPaymentRepository},
    shared_kernel::EventPublisher,
};

use crate::{app_state::AppState, handlers};

/// Fail-closed policy for a `(method, path)` absent from the table: nobody satisfies it.
const DENY_ALL_POLICY: RouteAccessPolicy = RouteAccessPolicy::AnyOf(&[]);

/// Builds the `recurring_service` Axum [`Router`].
pub fn build_router<R, A, C, L, M, P>(state: AppState<R, A, C, L, M, P>) -> Router
where
    R: RecurringPaymentRepository + 'static,
    A: AccountAccessReader + 'static,
    C: CategoryRepository + 'static,
    L: LoanLinkReader + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_item_routes(Router::new(), &state);
    add_record_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

/// Looks up the entry policy for `(method, path)` in [`RECURRING_ROUTE_POLICIES`].
pub(crate) fn recurring_route_policy(method: &str, path: &str) -> RouteAccessPolicy {
    RECURRING_ROUTE_POLICIES
        .iter()
        .find(|row| row.method == method && row.path == path)
        .and_then(|row| match row.scope {
            RouteScope::FamilyScoped { policy } => Some(policy),
            RouteScope::IdentityOnly => None,
        })
        .unwrap_or(DENY_ALL_POLICY)
}

fn add_item_routes<R, A, C, L, M, P>(
    router: Router<AppState<R, A, C, L, M, P>>,
    state: &AppState<R, A, C, L, M, P>,
) -> Router<AppState<R, A, C, L, M, P>>
where
    R: RecurringPaymentRepository + 'static,
    A: AccountAccessReader + 'static,
    C: CategoryRepository + 'static,
    L: LoanLinkReader + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let collection = "/recurring";
    let item = "/recurring/{id}";
    let router = family_route(
        router,
        state,
        ("GET", collection),
        get(handlers::get_recurring_payments::<R, A, C, L, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", collection),
        post(handlers::post_recurring_payment::<R, A, C, L, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("GET", item),
        get(handlers::get_recurring_payment::<R, A, C, L, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("PUT", item),
        put(handlers::put_recurring_payment::<R, A, C, L, M, P>),
    );
    family_route(
        router,
        state,
        ("DELETE", item),
        delete(handlers::delete_recurring_payment::<R, A, C, L, M, P>),
    )
}

fn add_record_routes<R, A, C, L, M, P>(
    router: Router<AppState<R, A, C, L, M, P>>,
    state: &AppState<R, A, C, L, M, P>,
) -> Router<AppState<R, A, C, L, M, P>>
where
    R: RecurringPaymentRepository + 'static,
    A: AccountAccessReader + 'static,
    C: CategoryRepository + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let records = "/recurring/{id}/records";
    let router = family_route(
        router,
        state,
        ("GET", records),
        get(handlers::get_records::<R, A, C, L, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", records),
        post(handlers::post_record::<R, A, C, L, M, P>),
    );
    family_route(
        router,
        state,
        ("POST", "/recurring/{id}/records/{record_id}/reverse"),
        post(handlers::post_reverse_record::<R, A, C, L, M, P>),
    )
}

/// Adds one family-scoped route whose policy comes from [`RECURRING_ROUTE_POLICIES`].
fn family_route<R, A, C, L, M, P>(
    router: Router<AppState<R, A, C, L, M, P>>,
    state: &AppState<R, A, C, L, M, P>,
    (method, path): (&'static str, &'static str),
    method_router: MethodRouter<AppState<R, A, C, L, M, P>>,
) -> Router<AppState<R, A, C, L, M, P>>
where
    R: Send + Sync + 'static,
    A: Send + Sync + 'static,
    C: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let auth_state = FamilyAuthState {
        membership_reader: Arc::clone(&state.membership_reader),
        policy: recurring_route_policy(method, path),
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
    use api::auth::RECORD_RECURRING_PAYMENT_POLICY;
    use domain::shared_kernel::{FamilyActor, FamilyMemberCapability, MemberId, Role};

    use super::*;

    #[test]
    fn router_policies_are_read_from_recurring_route_policies_table() {
        for row in RECURRING_ROUTE_POLICIES {
            let RouteScope::FamilyScoped { policy } = row.scope else {
                panic!(
                    "recurring route {} {} must be family-scoped",
                    row.method, row.path
                );
            };
            assert_eq!(recurring_route_policy(row.method, row.path), policy);
        }
        assert_eq!(
            recurring_route_policy("POST", "/recurring/{id}/records"),
            RECORD_RECURRING_PAYMENT_POLICY
        );
        assert_eq!(
            recurring_route_policy("GET", "/recurring/{id}/records"),
            RouteAccessPolicy::Require(FamilyMemberCapability::ViewRecurring)
        );
        assert_eq!(
            recurring_route_policy("PUT", "/recurring/{id}"),
            RouteAccessPolicy::Require(FamilyMemberCapability::ManageRecurring)
        );
    }

    #[test]
    fn route_missing_from_table_fails_closed_even_for_owner() {
        let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
        let policy = recurring_route_policy("PATCH", "/recurring/{id}");
        assert_eq!(policy, DENY_ALL_POLICY);
        assert!(!policy.is_satisfied_by(owner));
    }
}
