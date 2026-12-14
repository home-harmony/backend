//! The Sprint 6 B0 skeleton router mounts every route of a policy table behind the real
//! authorization middleware and answers `501 NOT_IMPLEMENTED` to authorized callers.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use tower::ServiceExt;

use api::{
    auth::{
        BUDGET_ROUTE_POLICIES, FAMILY_ID_HEADER, GOALS_ROUTE_POLICIES, RECURRING_ROUTE_POLICIES,
        RoutePolicy, UserIdentity,
    },
    skeleton::not_implemented_router,
};
use domain::{
    errors::DomainError,
    family::{MemberAccess, MembershipReader},
    shared_kernel::{FamilyId, GuestPermission, MemberId, Role, UserId},
};

#[derive(Default)]
struct FakeMembershipReader {
    memberships: BTreeMap<(FamilyId, UserId), MemberAccess>,
}

impl MembershipReader for FakeMembershipReader {
    async fn find_active_membership(
        &self,
        family_id: FamilyId,
        user_id: UserId,
    ) -> Result<Option<MemberAccess>, DomainError> {
        Ok(self.memberships.get(&(family_id, user_id)).cloned())
    }

    async fn is_active_member(
        &self,
        family_id: FamilyId,
        member_id: MemberId,
    ) -> Result<bool, DomainError> {
        Ok(self
            .memberships
            .iter()
            .any(|((fid, _), access)| *fid == family_id && access.member_id == member_id))
    }
}

struct Fixture {
    family_id: FamilyId,
    user_id: UserId,
    router: Router,
}

fn fixture(
    policies: &'static [RoutePolicy],
    role: Role,
    permissions: &[GuestPermission],
) -> Fixture {
    let family_id = FamilyId::new_v4();
    let user_id = UserId::new_v4();
    let mut reader = FakeMembershipReader::default();
    reader.memberships.insert(
        (family_id, user_id),
        MemberAccess {
            member_id: MemberId::new_v4(),
            role,
            permissions: permissions.to_vec(),
        },
    );
    Fixture {
        family_id,
        user_id,
        router: not_implemented_router(policies, Arc::new(reader)),
    }
}

/// Replaces `{param}` segments with a v4 UUID (path ids are not parsed by the skeleton).
fn concrete_path(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment == "{year}" {
                "2027".to_owned()
            } else if segment == "{month}" {
                "01".to_owned()
            } else if segment.starts_with('{') {
                uuid::Uuid::new_v4().to_string()
            } else {
                segment.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn call(fx: &Fixture, row: &RoutePolicy) -> TestResult<(StatusCode, String)> {
    let method = Method::from_bytes(row.method.as_bytes())?;
    let mut req = Request::builder()
        .method(method)
        .uri(concrete_path(row.path))
        .header(FAMILY_ID_HEADER, fx.family_id.to_string())
        .body(Body::empty())?;
    req.extensions_mut().insert(UserIdentity {
        user_id: fx.user_id,
        email: None,
    });
    let resp = fx.router.clone().oneshot(req).await?;
    let status = resp.status();
    let body = to_bytes(resp.into_body(), usize::MAX).await?;
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

#[tokio::test]
async fn owner_gets_501_on_every_declared_route() -> TestResult {
    for policies in [
        RECURRING_ROUTE_POLICIES,
        BUDGET_ROUTE_POLICIES,
        GOALS_ROUTE_POLICIES,
    ] {
        let fx = fixture(policies, Role::Owner, &[]);
        for row in policies {
            let (status, body) = call(&fx, row).await?;
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "{} {}",
                row.method,
                row.path
            );
            assert!(
                body.contains("\"NOT_IMPLEMENTED\""),
                "{} {}: {body}",
                row.method,
                row.path
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn policy_runs_before_the_placeholder() -> TestResult {
    let fx = fixture(BUDGET_ROUTE_POLICIES, Role::Member, &[]);
    for row in BUDGET_ROUTE_POLICIES {
        let (status, body) = call(&fx, row).await?;
        if row.method == "GET" {
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "{} {}",
                row.method,
                row.path
            );
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{} {}", row.method, row.path);
            assert!(body.contains("\"INSUFFICIENT_ROLE\""), "{body}");
        }
    }

    let child = fixture(RECURRING_ROUTE_POLICIES, Role::Child, &[]);
    for row in RECURRING_ROUTE_POLICIES {
        let (status, _) = call(&child, row).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{} {}", row.method, row.path);
    }
    Ok(())
}

#[tokio::test]
async fn caller_outside_the_family_is_refused() -> TestResult {
    let fx = fixture(GOALS_ROUTE_POLICIES, Role::Owner, &[]);
    let stranger = Fixture {
        family_id: fx.family_id,
        user_id: UserId::new_v4(),
        router: fx.router.clone(),
    };
    let (status, body) = call(&stranger, &GOALS_ROUTE_POLICIES[0]).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("\"USER_NOT_IN_FAMILY\""), "{body}");
    Ok(())
}
