//! Axum router wiring for `planning_service` (`/goals*`).
//!
//! Every route's entry policy is read from [`api::auth::GOALS_ROUTE_POLICIES`] (`SG-30..33`), so
//! the router and the documented policy table cannot drift; a route missing from the table fails
//! closed.

use std::sync::Arc;

use axum::{
    Router, middleware,
    routing::{MethodRouter, delete, get, post, put},
};

use api::{
    auth::{
        FamilyAuthState, GOALS_ROUTE_POLICIES, RouteAccessPolicy, RouteScope,
        family_auth_middleware, lambda_identity_middleware,
    },
    response::{no_store_cache_layer, nosniff_layer},
};
use domain::{
    family::MembershipReader, ledger::AccountAccessReader, planning::SavingsGoalRepository,
    shared_kernel::EventPublisher,
};

use crate::{app_state::AppState, handlers};

/// Fail-closed policy for a `(method, path)` absent from the table: nobody satisfies it.
const DENY_ALL_POLICY: RouteAccessPolicy = RouteAccessPolicy::AnyOf(&[]);

/// Builds the `planning_service` Axum [`Router`].
pub fn build_router<R, A, M, P>(state: AppState<R, A, M, P>) -> Router
where
    R: SavingsGoalRepository + 'static,
    A: AccountAccessReader + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let router = add_goal_routes(Router::new(), &state);
    add_contribution_routes(router, &state)
        .layer(middleware::from_fn(lambda_identity_middleware))
        .layer(nosniff_layer())
        .layer(no_store_cache_layer())
        .with_state(state)
}

/// Looks up the entry policy for `(method, path)` in [`GOALS_ROUTE_POLICIES`].
pub(crate) fn goals_route_policy(method: &str, path: &str) -> RouteAccessPolicy {
    GOALS_ROUTE_POLICIES
        .iter()
        .find(|row| row.method == method && row.path == path)
        .and_then(|row| match row.scope {
            RouteScope::FamilyScoped { policy } => Some(policy),
            RouteScope::IdentityOnly => None,
        })
        .unwrap_or(DENY_ALL_POLICY)
}

fn add_goal_routes<R, A, M, P>(
    router: Router<AppState<R, A, M, P>>,
    state: &AppState<R, A, M, P>,
) -> Router<AppState<R, A, M, P>>
where
    R: SavingsGoalRepository + 'static,
    A: AccountAccessReader + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let collection = "/goals";
    let item = "/goals/{id}";
    let router = family_route(
        router,
        state,
        ("GET", collection),
        get(handlers::get_goals::<R, A, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", collection),
        post(handlers::post_goal::<R, A, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("GET", item),
        get(handlers::get_goal::<R, A, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("PUT", item),
        put(handlers::put_goal::<R, A, M, P>),
    );
    family_route(
        router,
        state,
        ("DELETE", item),
        delete(handlers::delete_goal::<R, A, M, P>),
    )
}

fn add_contribution_routes<R, A, M, P>(
    router: Router<AppState<R, A, M, P>>,
    state: &AppState<R, A, M, P>,
) -> Router<AppState<R, A, M, P>>
where
    R: SavingsGoalRepository + 'static,
    A: AccountAccessReader + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + 'static,
{
    let contributions = "/goals/{id}/contributions";
    let router = family_route(
        router,
        state,
        ("GET", contributions),
        get(handlers::get_contributions::<R, A, M, P>),
    );
    let router = family_route(
        router,
        state,
        ("POST", contributions),
        post(handlers::post_contribution::<R, A, M, P>),
    );
    family_route(
        router,
        state,
        (
            "POST",
            "/goals/{id}/contributions/{contribution_id}/reverse",
        ),
        post(handlers::post_reverse_contribution::<R, A, M, P>),
    )
}

/// Adds one family-scoped route whose policy comes from [`GOALS_ROUTE_POLICIES`].
fn family_route<R, A, M, P>(
    router: Router<AppState<R, A, M, P>>,
    state: &AppState<R, A, M, P>,
    (method, path): (&'static str, &'static str),
    method_router: MethodRouter<AppState<R, A, M, P>>,
) -> Router<AppState<R, A, M, P>>
where
    R: Send + Sync + 'static,
    A: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let auth_state = FamilyAuthState {
        membership_reader: Arc::clone(&state.membership_reader),
        policy: goals_route_policy(method, path),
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
    use domain::shared_kernel::{FamilyActor, FamilyMemberCapability, MemberId, Role};

    use super::*;

    #[test]
    fn router_policies_are_read_from_goals_route_policies_table() {
        for row in GOALS_ROUTE_POLICIES {
            let RouteScope::FamilyScoped { policy } = row.scope else {
                panic!(
                    "goal route {} {} must be family-scoped",
                    row.method, row.path
                );
            };
            assert_eq!(goals_route_policy(row.method, row.path), policy);
        }
        assert_eq!(
            goals_route_policy("GET", "/goals/{id}/contributions"),
            RouteAccessPolicy::Require(FamilyMemberCapability::ViewGoals)
        );
        assert_eq!(
            goals_route_policy("POST", "/goals/{id}/contributions"),
            RouteAccessPolicy::Require(FamilyMemberCapability::ContributeToGoal)
        );
        assert_eq!(
            goals_route_policy("PUT", "/goals/{id}"),
            RouteAccessPolicy::Require(FamilyMemberCapability::ManageGoals)
        );
    }

    #[test]
    fn route_missing_from_table_fails_closed_even_for_owner() {
        let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
        let policy = goals_route_policy("PATCH", "/goals/{id}");
        assert_eq!(policy, DENY_ALL_POLICY);
        assert!(!policy.is_satisfied_by(owner));
    }
}
