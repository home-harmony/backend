//! Layer 2b Axum `oneshot()` integration tests for `/loan-kinds` in `debt_planner_service`.

mod common;

use std::sync::Arc;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use serde_json::json;
use uuid::Uuid;

use common::{
    InMemoryLoanKindRepo, InMemoryMembershipReader, RoleMatrixFixture, TestActor, assert_problem,
    assert_security_headers, delete_req, get_req, post_req, put_req, request_with_auth,
    seed_custom_kind, seed_system_kind, send, send_json, test_app,
};
use domain::{
    debt::{DebtEvent, LoanKindRepository},
    events::DomainEvent,
    shared_kernel::{FamilyActor, FamilyId, LoanKindId, MemberId, Role},
};
use infrastructure::events::SpyPublisher;

#[tokio::test]
async fn post_put_and_delete_custom_loan_kind_lifecycle() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let repo = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![sys]));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, repo, Arc::clone(&spy));

    let req = post_req(
        "/loan-kinds",
        fx.owner.user_id,
        &fx.family_header(),
        r#"{"name":"  Credit Prima Casa  "}"#,
    )
    .unwrap();
    let (status, headers, created) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(created["family_id"], fx.family_id.to_string());
    assert_eq!(created["is_system"], false);
    assert_eq!(created["name"], "Credit Prima Casa");
    let kind_id = assert_custom_code_and_event(&created, &fx, &spy)
        .await
        .unwrap();
    assert_rename_and_delete(app, &fx, kind_id, &spy)
        .await
        .unwrap();
}

#[tokio::test]
async fn get_loan_kinds_filters_soft_deleted_and_validates_query_param() {
    let fx = RoleMatrixFixture::new();
    let app = seeded_visibility_app(&fx).unwrap();
    let fid = fx.family_header();

    let req = get_req("/loan-kinds", fx.guest_view_loans.user_id, &fid).unwrap();
    let (status, _, active_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(active_body["items"].as_array().unwrap().len(), 2);

    let req = get_req("/loan-kinds?include_deleted=true", fx.owner.user_id, &fid).unwrap();
    let (status, _, all_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(all_body["items"].as_array().unwrap().len(), 3);

    let bad = get_req("/loan-kinds?include_deleted=bad", fx.owner.user_id, &fid).unwrap();
    assert_problem(app, bad, StatusCode::BAD_REQUEST, "INVALID_QUERY_PARAM")
        .await
        .unwrap();
}

#[tokio::test]
async fn get_loan_kinds_enforces_seven_actor_rbac_and_auth_guards() {
    let fx = RoleMatrixFixture::new();
    let app = empty_app(&fx);
    for (actor, allowed) in read_rbac_cases(&fx) {
        assert_get_rbac_case(app.clone(), actor, &fx.family_header(), allowed)
            .await
            .unwrap();
    }
    assert_claim_guards(app.clone(), &fx).await.unwrap();
    assert_family_header_guards(app, &fx).await.unwrap();
}

#[tokio::test]
async fn loan_kinds_mutations_enforce_seven_actor_manage_loans_matrix() {
    let fx = RoleMatrixFixture::new();
    let custom = seed_custom_kind(fx.family_id, "Existing").unwrap();
    let repo = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![custom.clone()]));
    let app = app_with(&fx, repo, Arc::new(SpyPublisher::new()));

    for (actor, allowed) in write_rbac_cases(&fx) {
        assert_write_rbac_case(
            app.clone(),
            actor,
            &fx.family_header(),
            custom.id(),
            allowed,
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn loan_kinds_rejects_malformed_and_v7_path_ids() {
    let fx = RoleMatrixFixture::new();
    let app = empty_app(&fx);
    for bad in ["not-a-uuid".to_owned(), Uuid::now_v7().to_string()] {
        assert_bad_path_id(app.clone(), &fx, &bad).await.unwrap();
    }
}

#[tokio::test]
async fn loan_kinds_rejects_unknown_json_fields_and_invalid_vo_names() {
    let fx = RoleMatrixFixture::new();
    let app = empty_app(&fx);
    let fid = fx.family_header();
    let uid = fx.owner.user_id;

    let unknown = post_req("/loan-kinds", uid, &fid, r#"{"name":"A","code":"x"}"#).unwrap();
    let blank = post_req("/loan-kinds", uid, &fid, r#"{"name":"   "}"#).unwrap();
    let bidi = post_req("/loan-kinds", uid, &fid, r#"{"name":"Kind\u202E"}"#).unwrap();
    assert_problem(
        app.clone(),
        unknown,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await
    .unwrap();
    assert_problem(
        app.clone(),
        blank,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_LOAN_KIND_NAME",
    )
    .await
    .unwrap();
    assert_problem(
        app,
        bidi,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_LOAN_KIND_NAME",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn loan_kinds_rejects_system_mutations_and_deleted_rows() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let mut del = seed_custom_kind(fx.family_id, "Deleted").unwrap();
    del.soft_delete(FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]))
        .unwrap();
    let repo = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![
        sys.clone(),
        del.clone(),
    ]));
    let app = app_with(&fx, repo, Arc::new(SpyPublisher::new()));

    assert_kind_problem(
        app.clone(),
        &fx,
        sys.id(),
        StatusCode::CONFLICT,
        "CANNOT_MODIFY_SYSTEM_LOAN_KIND",
    )
    .await
    .unwrap();
    assert_kind_problem(app, &fx, del.id(), StatusCode::GONE, "LOAN_KIND_DELETED")
        .await
        .unwrap();
}

#[tokio::test]
async fn loan_kinds_returns_404_for_foreign_or_unknown_targets() {
    let fx = RoleMatrixFixture::new();
    let foreign = seed_custom_kind(FamilyId::new_v4(), "Foreign").unwrap();
    let repo = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![foreign.clone()]));
    let app = app_with(&fx, repo, Arc::new(SpyPublisher::new()));

    assert_kind_problem(
        app.clone(),
        &fx,
        foreign.id(),
        StatusCode::NOT_FOUND,
        "LOAN_KIND_NOT_FOUND",
    )
    .await
    .unwrap();
    assert_kind_problem(
        app,
        &fx,
        LoanKindId::new_v4(),
        StatusCode::NOT_FOUND,
        "LOAN_KIND_NOT_FOUND",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn post_loan_kinds_returns_500_with_masked_detail_on_repo_failure() {
    let fx = RoleMatrixFixture::new();
    let spy = Arc::new(SpyPublisher::new());
    let repo = Arc::new(InMemoryLoanKindRepo::failing("secret sql host"));
    let app = app_with(&fx, repo, Arc::clone(&spy));
    let req = post_req(
        "/loan-kinds",
        fx.owner.user_id,
        &fx.family_header(),
        r#"{"name":"Boat"}"#,
    )
    .unwrap();
    let problem = assert_problem(
        app,
        req,
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
    )
    .await
    .unwrap();
    assert!(!problem["detail"].as_str().unwrap().contains("secret sql"));
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_loan_kinds_returns_201_when_event_publish_fails() {
    let fx = RoleMatrixFixture::new();
    let healthy_repo = Arc::new(InMemoryLoanKindRepo::default());
    let app = app_with(
        &fx,
        Arc::clone(&healthy_repo),
        Arc::new(SpyPublisher::failing("throttled")),
    );
    let req = post_req(
        "/loan-kinds",
        fx.owner.user_id,
        &fx.family_header(),
        r#"{"name":"Boat"}"#,
    )
    .unwrap();
    let (status, _, _) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        healthy_repo
            .list_for_family(fx.family_id, false)
            .await
            .unwrap()
            .len(),
        1
    );
}

fn empty_app(fx: &RoleMatrixFixture) -> Router {
    app_with(
        fx,
        Arc::new(InMemoryLoanKindRepo::default()),
        Arc::new(SpyPublisher::new()),
    )
}

fn app_with(
    fx: &RoleMatrixFixture,
    repo: Arc<InMemoryLoanKindRepo>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(fx)),
        spy,
    )
}

fn seeded_visibility_app(fx: &RoleMatrixFixture) -> anyhow::Result<Router> {
    let sys = seed_system_kind("mortgage", "Mortgage", 1)?;
    let active = seed_custom_kind(fx.family_id, "Prima Casa")?;
    let mut deleted = seed_custom_kind(fx.family_id, "Retired Kind")?;
    deleted.soft_delete(FamilyActor::new(fx.owner.member_id, Role::Owner, &[]))?;
    let foreign = seed_custom_kind(fx.other_family_id, "Foreign Kind")?;
    let repo = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![
        sys, active, deleted, foreign,
    ]));
    Ok(app_with(fx, repo, Arc::new(SpyPublisher::new())))
}

async fn assert_custom_code_and_event(
    created: &serde_json::Value,
    fx: &RoleMatrixFixture,
    spy: &SpyPublisher,
) -> anyhow::Result<LoanKindId> {
    let code = created["code"].as_str().unwrap_or_default();
    anyhow::ensure!(code.starts_with("custom_") && code.len() == 19);
    let kind_id: LoanKindId = created["id"].as_str().unwrap_or_default().parse()?;
    let events = spy.events().await;
    anyhow::ensure!(events.len() == 1);
    anyhow::ensure!(matches!(
        &events[0],
        DomainEvent::Debt(DebtEvent::LoanKindCreated { family_id, loan_kind_id, .. })
            if *family_id == fx.family_id && *loan_kind_id == kind_id
    ));
    Ok(kind_id)
}

async fn assert_rename_and_delete(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
    spy: &SpyPublisher,
) -> anyhow::Result<()> {
    let path = format!("/loan-kinds/{kind_id}");
    let req = put_req(
        &path,
        fx.member.user_id,
        &fx.family_header(),
        &json!({ "name": "Housing Loan" }).to_string(),
    )?;
    let (status, _, renamed) = send_json(app.clone(), req).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["name"], "Housing Loan");
    assert_eq!(spy.events().await.len(), 1);

    let resp = send(
        app,
        delete_req(&path, fx.owner.user_id, &fx.family_header())?,
    )
    .await?;
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    assert_security_headers(&resp.headers)?;
    assert_eq!(spy.events().await.len(), 1);
    Ok(())
}

fn read_rbac_cases(fx: &RoleMatrixFixture) -> [(&TestActor, bool); 7] {
    [
        (&fx.owner, true),
        (&fx.member, true),
        (&fx.child, false),
        (&fx.guest_none, false),
        (&fx.guest_view_loans, true),
        (&fx.guest_record_any, false),
        (&fx.guest_all, true),
    ]
}

fn write_rbac_cases(fx: &RoleMatrixFixture) -> [(&TestActor, bool); 7] {
    [
        (&fx.owner, true),
        (&fx.member, true),
        (&fx.child, false),
        (&fx.guest_none, false),
        (&fx.guest_view_loans, false),
        (&fx.guest_record_any, false),
        (&fx.guest_all, false),
    ]
}

async fn assert_get_rbac_case(
    app: Router,
    actor: &TestActor,
    fid: &str,
    allowed: bool,
) -> anyhow::Result<()> {
    let req = get_req("/loan-kinds", actor.user_id, fid)?;
    if allowed {
        anyhow::ensure!(send(app, req).await?.status == StatusCode::OK);
        return Ok(());
    }
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await?;
    Ok(())
}

async fn assert_write_rbac_case(
    app: Router,
    actor: &TestActor,
    fid: &str,
    id: LoanKindId,
    allowed: bool,
) -> anyhow::Result<()> {
    let create = post_req("/loan-kinds", actor.user_id, fid, r#"{"name":"Test Kind"}"#)?;
    let rename = put_req(
        &format!("/loan-kinds/{id}"),
        actor.user_id,
        fid,
        r#"{"name":"X"}"#,
    )?;
    let delete = delete_req(&format!("/loan-kinds/{id}"), actor.user_id, fid)?;
    if allowed {
        anyhow::ensure!(send(app.clone(), create).await?.status == StatusCode::CREATED);
        anyhow::ensure!(send(app, rename).await?.status == StatusCode::OK);
        return Ok(());
    }
    assert_problem(
        app.clone(),
        create,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;
    assert_problem(
        app.clone(),
        rename,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;
    assert_problem(app, delete, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await?;
    Ok(())
}

async fn assert_claim_guards(app: Router, fx: &RoleMatrixFixture) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let no_claims = request_with_auth(Method::GET, "/loan-kinds", None, Some(&fid), None)?;
    let no_family = request_with_auth(
        Method::GET,
        "/loan-kinds",
        Some(fx.owner.user_id),
        None,
        None,
    )?;
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await?;
    assert_problem(app, no_family, StatusCode::BAD_REQUEST, "MISSING_FAMILY_ID").await?;
    Ok(())
}

async fn assert_family_header_guards(app: Router, fx: &RoleMatrixFixture) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let bad_family = request_with_auth(
        Method::GET,
        "/loan-kinds",
        Some(fx.owner.user_id),
        Some("bad"),
        None,
    )?;
    let outsider = get_req("/loan-kinds", fx.outsider_user_id, &fid)?;
    assert_problem(
        app.clone(),
        bad_family,
        StatusCode::BAD_REQUEST,
        "INVALID_FAMILY_ID",
    )
    .await?;
    assert_problem(app, outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY").await?;
    Ok(())
}

async fn assert_bad_path_id(app: Router, fx: &RoleMatrixFixture, bad: &str) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let put = put_req(&format!("/loan-kinds/{bad}"), uid, &fid, r#"{"name":"A"}"#)?;
    let del = delete_req(&format!("/loan-kinds/{bad}"), uid, &fid)?;
    assert_problem(
        app.clone(),
        put,
        StatusCode::BAD_REQUEST,
        "INVALID_LOAN_KIND_ID",
    )
    .await?;
    assert_problem(app, del, StatusCode::BAD_REQUEST, "INVALID_LOAN_KIND_ID").await?;
    Ok(())
}

async fn assert_kind_problem(
    app: Router,
    fx: &RoleMatrixFixture,
    id: LoanKindId,
    status: StatusCode,
    code: &str,
) -> anyhow::Result<()> {
    let path = format!("/loan-kinds/{id}");
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    assert_problem(
        app.clone(),
        put_req(&path, uid, &fid, r#"{"name":"X"}"#)?,
        status,
        code,
    )
    .await?;
    assert_problem(app, delete_req(&path, uid, &fid)?, status, code).await?;
    Ok(())
}
