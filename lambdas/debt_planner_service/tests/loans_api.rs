//! Layer 2b Axum `oneshot()` integration tests for `/loans` in `debt_planner_service`.

mod common;

use std::sync::Arc;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader, RoleMatrixFixture, TestActor,
    assert_problem, assert_security_headers, delete_req, get_req, post_req, put_req,
    request_with_auth, seed_custom_kind, seed_system_kind, send, send_json, test_app_with_loans,
};
use domain::{
    debt::{
        AnnualInterestRate, DebtEvent, LenderName, Loan, LoanKind, LoanName, LoanParams,
        LoanRepository, LoanStatus,
    },
    events::DomainEvent,
    shared_kernel::{
        CurrencyCode, FamilyActor, FamilyId, LoanId, LoanKindId, MemberId, NonNegativeMoney,
        PositiveMoney, Role,
    },
};
use infrastructure::events::SpyPublisher;

#[tokio::test]
async fn post_get_put_and_delete_loan_lifecycle() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let custom = seed_custom_kind(fx.family_id, "Prima Casa").unwrap();
    let kinds = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![
        sys.clone(),
        custom.clone(),
    ]));
    let loans = Arc::new(InMemoryLoanRepo::default());
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, kinds, Arc::clone(&loans), Arc::clone(&spy));

    let payload = create_loan_body(sys.id(), "EUR");
    let req = post_req(
        "/loans",
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, headers, created) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    let loan_id = assert_created_loan_json(&created, &fx, &sys).unwrap();
    assert_eq!(spy.events().await.len(), 1);
    assert_update_get_and_delete(app, &fx, loan_id, custom.id(), &spy)
        .await
        .unwrap();
}

#[tokio::test]
async fn get_loans_and_get_loan_filter_deleted_and_enforce_410_404() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let active = sample_loan(fx.family_id, sys.id(), "Active", LoanStatus::Active, None);
    let del_at = DateTime::UNIX_EPOCH;
    let deleted = sample_loan(
        fx.family_id,
        sys.id(),
        "Old",
        LoanStatus::Paused,
        Some(del_at),
    );
    let kn = sys.name().clone();
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (active.clone(), kn.clone()),
        (deleted.clone(), kn),
    ]));
    let app = app_with(&fx, empty_kinds(sys), loans, Arc::new(SpyPublisher::new()));
    assert_list_visibility(app.clone(), &fx).await.unwrap();
    assert_item_get_visibility(app, &fx, active.id(), deleted.id())
        .await
        .unwrap();
}

#[tokio::test]
async fn loans_read_routes_enforce_seven_actor_view_loans_rbac() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(fx.family_id, sys.id(), "Active", LoanStatus::Active, None);
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        sys.name().clone(),
    )]));
    let app = app_with(&fx, empty_kinds(sys), loans, Arc::new(SpyPublisher::new()));
    for (actor, allowed) in read_rbac_cases(&fx) {
        assert_read_rbac(app.clone(), actor, &fx.family_header(), loan.id(), allowed)
            .await
            .unwrap();
    }
    let fid = fx.family_header();
    let no_claims = request_with_auth(Method::GET, "/loans", None, Some(&fid), None).unwrap();
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap();
    assert_problem(
        app,
        get_req("/loans", fx.outsider_user_id, &fid).unwrap(),
        StatusCode::FORBIDDEN,
        "USER_NOT_IN_FAMILY",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn loans_write_routes_enforce_seven_actor_manage_loans_rbac() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(fx.family_id, sys.id(), "Active", LoanStatus::Active, None);
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        sys.name().clone(),
    )]));
    let app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        loans,
        Arc::new(SpyPublisher::new()),
    );

    for (actor, allowed) in write_rbac_cases(&fx) {
        assert_write_rbac(
            app.clone(),
            actor,
            &fx.family_header(),
            sys.id(),
            loan.id(),
            allowed,
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn loans_rejects_bad_ids_unknown_fields_and_invalid_body_uuids() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(fx.family_id, sys.id(), "Active", LoanStatus::Active, None);
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        sys.name().clone(),
    )]));
    let app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        loans,
        Arc::new(SpyPublisher::new()),
    );
    for bad in ["not-a-uuid".to_owned(), Uuid::now_v7().to_string()] {
        assert_bad_loan_path_id(app.clone(), &fx, sys.id(), &bad)
            .await
            .unwrap();
    }
    assert_rejected_post_json(app.clone(), &fx, sys.id())
        .await
        .unwrap();
    assert_rejected_put_json(app, &fx, sys.id(), loan.id())
        .await
        .unwrap();
}

#[tokio::test]
async fn loans_rejects_foreign_or_deleted_kinds_and_invalid_status_transitions() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let foreign_kind = seed_custom_kind(FamilyId::new_v4(), "Foreign").unwrap();
    let mut del_kind = seed_custom_kind(fx.family_id, "Deleted").unwrap();
    del_kind
        .soft_delete(FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]))
        .unwrap();
    let paid_off = sample_loan(fx.family_id, sys.id(), "Paid", LoanStatus::PaidOff, None);
    let active = sample_loan(fx.family_id, sys.id(), "Act", LoanStatus::Active, None);
    let kinds = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![
        sys.clone(),
        foreign_kind.clone(),
        del_kind.clone(),
    ]));
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (paid_off.clone(), sys.name().clone()),
        (active.clone(), sys.name().clone()),
    ]));
    let app = app_with(&fx, kinds, loans, Arc::new(SpyPublisher::new()));
    assert_kind_errors(
        app.clone(),
        &fx,
        foreign_kind.id(),
        del_kind.id(),
        active.id(),
    )
    .await
    .unwrap();
    assert_status_transition_errors(app, &fx, sys.id(), active.id(), paid_off.id())
        .await
        .unwrap();
}

#[tokio::test]
async fn ln_05_put_loan_with_unchanged_soft_deleted_kind_returns_200() {
    let fx = RoleMatrixFixture::new();
    let mut retired = seed_custom_kind(fx.family_id, "Retired").unwrap();
    let on_retired = sample_loan(fx.family_id, retired.id(), "Kept", LoanStatus::Active, None);
    retired
        .soft_delete_at(
            FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]),
            DateTime::UNIX_EPOCH,
        )
        .unwrap();
    let kinds = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![retired.clone()]));
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        on_retired.clone(),
        retired.name().clone(),
    )]));
    let app = app_with(&fx, kinds, loans, Arc::new(SpyPublisher::new()));
    let body = update_loan_body(retired.id(), "paused").to_string();
    let path = format!("/loans/{}", on_retired.id());
    let req = put_req(&path, fx.owner.user_id, &fx.family_header(), &body).unwrap();
    let (status, _, json) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["loan_kind_id"], retired.id().to_string());
    assert_eq!(json["status"], "paused");
}

#[tokio::test]
async fn ln_49_post_and_put_loans_validate_payment_due_day_with_422() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        Arc::new(InMemoryLoanRepo::default()),
        Arc::new(SpyPublisher::new()),
    );
    let (fid, uid) = (fx.family_header(), fx.owner.user_id);

    // Omitted -> derived from next_payment_date (15); explicit 31 vs 2026-12-15 -> 422.
    let (status, _, created) = send_json(
        app.clone(),
        post_req(
            "/loans",
            uid,
            &fid,
            &create_loan_body(sys.id(), "EUR").to_string(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["payment_due_day"], 15);
    let mut mismatch = create_loan_body(sys.id(), "EUR");
    mismatch["payment_due_day"] = json!(31);
    let req = post_req("/loans", uid, &fid, &mismatch.to_string()).unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_PAYMENT_DUE_DAY",
    )
    .await
    .unwrap();

    // PUT moving to 2027-02-28 with day 31 keeps the anchor; day 30 with 2027-01-15 -> 422.
    let path = format!("/loans/{}", created["id"].as_str().unwrap_or_default());
    let mut end_of_month = update_loan_body(sys.id(), "active");
    end_of_month["next_payment_date"] = json!("2027-02-28");
    end_of_month["payment_due_day"] = json!(31);
    let req = put_req(&path, uid, &fid, &end_of_month.to_string()).unwrap();
    let (status, _, updated) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["payment_due_day"], 31);
    let mut bad_put = update_loan_body(sys.id(), "active");
    bad_put["payment_due_day"] = json!(30);
    let req = put_req(&path, uid, &fid, &bad_put.to_string()).unwrap();
    assert_problem(
        app,
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_PAYMENT_DUE_DAY",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn loans_validates_currency_money_rates_and_names() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(fx.family_id, sys.id(), "Active", LoanStatus::Active, None);
    let del = sample_loan(
        fx.family_id,
        sys.id(),
        "Deleted",
        LoanStatus::Paused,
        Some(DateTime::UNIX_EPOCH),
    );
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (loan.clone(), sys.name().clone()),
        (del.clone(), sys.name().clone()),
    ]));
    let app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        loans,
        Arc::new(SpyPublisher::new()),
    );
    assert_currency_mismatch_errors(app.clone(), &fx, sys.id(), loan.id())
        .await
        .unwrap();
    assert_negative_and_zero_money_errors(app.clone(), &fx, sys.id())
        .await
        .unwrap();
    assert_rate_and_name_errors(app.clone(), &fx, sys.id())
        .await
        .unwrap();
    assert_deleted_put_returns_410(app, &fx, sys.id(), del.id())
        .await
        .unwrap();
}

#[tokio::test]
async fn ln_09_put_rejects_linked_account_id_and_failed_post_link_stores_nothing() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let existing = sample_loan(fx.family_id, sys.id(), "Existing", LoanStatus::Active, None);
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        existing.clone(),
        sys.name().clone(),
    )]));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        Arc::clone(&loans),
        Arc::clone(&spy),
    );
    let fid = fx.family_header();

    // `LN-57`: POST accepts `linked_account_id`; an unknown card fails and stores nothing.
    let mut post_body = create_loan_body(sys.id(), "EUR");
    post_body["linked_account_id"] = json!(Uuid::new_v4().to_string());
    assert_problem(
        app.clone(),
        post_req("/loans", fx.owner.user_id, &fid, &post_body.to_string()).unwrap(),
        StatusCode::NOT_FOUND,
        "ACCOUNT_NOT_FOUND",
    )
    .await
    .unwrap();

    let mut put_body = update_loan_body(sys.id(), "active");
    put_body["linked_account_id"] = json!(Uuid::new_v4().to_string());
    assert_problem(
        app,
        put_req(
            &format!("/loans/{}", existing.id()),
            fx.owner.user_id,
            &fid,
            &put_body.to_string(),
        )
        .unwrap(),
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await
    .unwrap();

    assert_eq!(loans.loans_snapshot().await.len(), 1);
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn get_loan_includes_suggested_next_payment_capped_or_null_when_paid_off() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let d = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
    let small_active = Loan::reconstitute(LoanParams {
        id: LoanId::new_v4(),
        family_id: fx.family_id,
        name: LoanName::try_new("Almost Paid").unwrap(),
        lender: None,
        loan_kind_id: sys.id(),
        linked_account_id: None,
        principal: PositiveMoney::new(dec!(2000.00), eur.clone()).unwrap(),
        current_balance: NonNegativeMoney::new(dec!(100.00), eur.clone()).unwrap(),
        annual_interest_rate: AnnualInterestRate::from_percent_str("12").unwrap(),
        monthly_payment: PositiveMoney::new(dec!(250.00), eur).unwrap(),
        next_payment_date: d,
        payment_due_day: 15,
        opened_date: d,
        expected_payoff_date: None,
        status: LoanStatus::Active,
        created_at: DateTime::UNIX_EPOCH,
        deleted_at: None,
    });
    let paid_off = sample_loan(fx.family_id, sys.id(), "Settled", LoanStatus::PaidOff, None);
    let loans = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (small_active.clone(), sys.name().clone()),
        (paid_off.clone(), sys.name().clone()),
    ]));
    let app = app_with(&fx, empty_kinds(sys), loans, Arc::new(SpyPublisher::new()));
    let fid = fx.family_header();

    let (st1, _, active_json) = send_json(
        app.clone(),
        get_req(
            &format!("/loans/{}", small_active.id()),
            fx.guest_view_loans.user_id,
            &fid,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(
        active_json["suggested_next_payment"]["amount"]["amount"],
        "101.00"
    );
    assert_eq!(
        active_json["suggested_next_payment"]["principal_portion"]["amount"],
        "100.00"
    );
    assert_eq!(
        active_json["suggested_next_payment"]["interest_portion"]["amount"],
        "1.00"
    );

    let (st2, _, paid_json) = send_json(
        app,
        get_req(
            &format!("/loans/{}", paid_off.id()),
            fx.guest_view_loans.user_id,
            &fid,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert!(paid_json["suggested_next_payment"].is_null());
}

#[tokio::test]
async fn post_loans_masks_repo_errors_with_500_internal_error() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let spy = Arc::new(SpyPublisher::new());
    let fail_app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        Arc::new(InMemoryLoanRepo::failing("db host leaked")),
        Arc::clone(&spy),
    );
    let req = post_req(
        "/loans",
        fx.owner.user_id,
        &fx.family_header(),
        &create_loan_body(sys.id(), "EUR").to_string(),
    )
    .unwrap();
    let problem = assert_problem(
        fail_app,
        req,
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
    )
    .await
    .unwrap();
    assert!(!problem["detail"].as_str().unwrap().contains("db host"));
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_loans_returns_201_when_event_publish_fails() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let healthy_loans = Arc::new(InMemoryLoanRepo::default());
    let app = app_with(
        &fx,
        empty_kinds(sys.clone()),
        Arc::clone(&healthy_loans),
        Arc::new(SpyPublisher::failing("throttled")),
    );
    let req = post_req(
        "/loans",
        fx.owner.user_id,
        &fx.family_header(),
        &create_loan_body(sys.id(), "EUR").to_string(),
    )
    .unwrap();
    let (status, _, _) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        healthy_loans
            .list_for_family(fx.family_id, false)
            .await
            .unwrap()
            .len(),
        1
    );
}

fn empty_kinds(kind: LoanKind) -> Arc<InMemoryLoanKindRepo> {
    Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind]))
}

fn app_with(
    fx: &RoleMatrixFixture,
    kinds: Arc<InMemoryLoanKindRepo>,
    loans: Arc<InMemoryLoanRepo>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app_with_loans(
        kinds,
        loans,
        Arc::new(InMemoryMembershipReader::from_fixture(fx)),
        spy,
    )
}

fn create_loan_body(kind_id: LoanKindId, currency: &str) -> Value {
    json!({
        "name": "Home Mortgage",
        "lender": "maib",
        "loan_kind_id": kind_id.to_string(),
        "principal": { "amount": "10000.00", "currency": currency },
        "current_balance": { "amount": "7500.00", "currency": currency },
        "annual_interest_rate_percent": "24.99",
        "monthly_payment": { "amount": "250.00", "currency": currency },
        "next_payment_date": "2026-12-15",
        "opened_date": "2025-03-01",
        "expected_payoff_date": "2029-03-01"
    })
}

fn update_loan_body(kind_id: LoanKindId, status: &str) -> Value {
    json!({
        "name": "Refinanced Mortgage",
        "lender": null,
        "loan_kind_id": kind_id.to_string(),
        "annual_interest_rate_percent": "7.50",
        "monthly_payment": { "amount": "300.00", "currency": "EUR" },
        "next_payment_date": "2027-01-15",
        "expected_payoff_date": null,
        "status": status
    })
}

fn assert_created_loan_json(
    created: &Value,
    fx: &RoleMatrixFixture,
    sys: &LoanKind,
) -> anyhow::Result<LoanId> {
    anyhow::ensure!(created["family_id"] == fx.family_id.to_string());
    anyhow::ensure!(created["loan_kind_id"] == sys.id().to_string());
    anyhow::ensure!(created["loan_kind_name"] == "Mortgage");
    anyhow::ensure!(created["annual_interest_rate_percent"] == "24.99");
    anyhow::ensure!(created["balance_source"] == "manual");
    anyhow::ensure!(created["status"] == "active");
    let id: LoanId = created["id"].as_str().unwrap_or_default().parse()?;
    Ok(id)
}

async fn assert_update_get_and_delete(
    app: Router,
    fx: &RoleMatrixFixture,
    loan_id: LoanId,
    new_kind_id: LoanKindId,
    spy: &SpyPublisher,
) -> anyhow::Result<()> {
    let path = format!("/loans/{loan_id}");
    let fid = fx.family_header();
    anyhow::ensure!(matches!(
        &spy.events().await[0],
        DomainEvent::Debt(DebtEvent::LoanRegistered { family_id, loan_id: lid, .. }) if *family_id == fx.family_id && *lid == loan_id
    ));
    let req = put_req(
        &path,
        fx.member.user_id,
        &fid,
        &update_loan_body(new_kind_id, "paused").to_string(),
    )?;
    let (status, _, updated) = send_json(app.clone(), req).await?;
    anyhow::ensure!(status == StatusCode::OK);
    anyhow::ensure!(updated["loan_kind_name"] == "Prima Casa");
    anyhow::ensure!(updated["annual_interest_rate_percent"] == "7.5");
    anyhow::ensure!(updated["status"] == "paused");
    anyhow::ensure!(updated["principal"]["amount"] == "10000.00");
    anyhow::ensure!(spy.events().await.len() == 1);

    let del = send(app.clone(), delete_req(&path, fx.owner.user_id, &fid)?).await?;
    anyhow::ensure!(del.status == StatusCode::NO_CONTENT);
    assert_problem(
        app,
        delete_req(&path, fx.owner.user_id, &fid)?,
        StatusCode::GONE,
        "LOAN_DELETED",
    )
    .await?;
    Ok(())
}

async fn assert_list_visibility(app: Router, fx: &RoleMatrixFixture) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.guest_view_loans.user_id;
    let (_, _, active_list) = send_json(app.clone(), get_req("/loans", uid, &fid)?).await?;
    anyhow::ensure!(active_list["items"].as_array().map(Vec::len) == Some(1));
    let (_, _, all_list) = send_json(
        app.clone(),
        get_req("/loans?include_deleted=true", uid, &fid)?,
    )
    .await?;
    anyhow::ensure!(all_list["items"].as_array().map(Vec::len) == Some(2));
    assert_problem(
        app,
        get_req("/loans?include_deleted=nope", uid, &fid)?,
        StatusCode::BAD_REQUEST,
        "INVALID_QUERY_PARAM",
    )
    .await?;
    Ok(())
}

async fn assert_item_get_visibility(
    app: Router,
    fx: &RoleMatrixFixture,
    active_id: LoanId,
    deleted_id: LoanId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.guest_view_loans.user_id;
    let (status, _, item) = send_json(
        app.clone(),
        get_req(&format!("/loans/{active_id}"), uid, &fid)?,
    )
    .await?;
    anyhow::ensure!(status == StatusCode::OK && item["id"] == active_id.to_string());
    anyhow::ensure!(item["suggested_next_payment"]["amount"]["amount"] == "250.00");
    assert_problem(
        app.clone(),
        get_req(&format!("/loans/{deleted_id}"), uid, &fid)?,
        StatusCode::GONE,
        "LOAN_DELETED",
    )
    .await?;
    assert_problem(
        app,
        get_req(&format!("/loans/{}", LoanId::new_v4()), uid, &fid)?,
        StatusCode::NOT_FOUND,
        "LOAN_NOT_FOUND",
    )
    .await?;
    Ok(())
}

async fn assert_read_rbac(
    app: Router,
    actor: &TestActor,
    fid: &str,
    loan_id: LoanId,
    allowed: bool,
) -> anyhow::Result<()> {
    let list_req = get_req("/loans", actor.user_id, fid)?;
    let item_req = get_req(&format!("/loans/{loan_id}"), actor.user_id, fid)?;
    if allowed {
        anyhow::ensure!(send(app.clone(), list_req).await?.status == StatusCode::OK);
        anyhow::ensure!(send(app, item_req).await?.status == StatusCode::OK);
        return Ok(());
    }
    assert_problem(
        app.clone(),
        list_req,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;
    assert_problem(app, item_req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await?;
    Ok(())
}

async fn assert_write_rbac(
    app: Router,
    actor: &TestActor,
    fid: &str,
    kind_id: LoanKindId,
    loan_id: LoanId,
    allowed: bool,
) -> anyhow::Result<()> {
    if allowed {
        return assert_write_allowed(app, actor, fid, kind_id, loan_id).await;
    }
    assert_write_forbidden(app, actor, fid, kind_id, loan_id).await
}

async fn assert_write_allowed(
    app: Router,
    actor: &TestActor,
    fid: &str,
    kind_id: LoanKindId,
    loan_id: LoanId,
) -> anyhow::Result<()> {
    let create = post_req(
        "/loans",
        actor.user_id,
        fid,
        &create_loan_body(kind_id, "EUR").to_string(),
    )?;
    let update = put_req(
        &format!("/loans/{loan_id}"),
        actor.user_id,
        fid,
        &update_loan_body(kind_id, "paused").to_string(),
    )?;
    anyhow::ensure!(send(app.clone(), create).await?.status == StatusCode::CREATED);
    anyhow::ensure!(send(app, update).await?.status == StatusCode::OK);
    Ok(())
}

async fn assert_write_forbidden(
    app: Router,
    actor: &TestActor,
    fid: &str,
    kind_id: LoanKindId,
    loan_id: LoanId,
) -> anyhow::Result<()> {
    let create = post_req(
        "/loans",
        actor.user_id,
        fid,
        &create_loan_body(kind_id, "EUR").to_string(),
    )?;
    let update = put_req(
        &format!("/loans/{loan_id}"),
        actor.user_id,
        fid,
        &update_loan_body(kind_id, "paused").to_string(),
    )?;
    let del = delete_req(&format!("/loans/{loan_id}"), actor.user_id, fid)?;
    assert_problem(
        app.clone(),
        create,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;
    assert_problem(
        app.clone(),
        update,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;
    assert_problem(app, del, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await?;
    Ok(())
}

async fn assert_bad_loan_path_id(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
    bad: &str,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let path = format!("/loans/{bad}");
    assert_problem(
        app.clone(),
        get_req(&path, uid, &fid)?,
        StatusCode::BAD_REQUEST,
        "INVALID_LOAN_ID",
    )
    .await?;
    assert_problem(
        app.clone(),
        put_req(
            &path,
            uid,
            &fid,
            &update_loan_body(kind_id, "paused").to_string(),
        )?,
        StatusCode::BAD_REQUEST,
        "INVALID_LOAN_ID",
    )
    .await?;
    assert_problem(
        app,
        delete_req(&path, uid, &fid)?,
        StatusCode::BAD_REQUEST,
        "INVALID_LOAN_ID",
    )
    .await?;
    Ok(())
}

async fn assert_rejected_post_json(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let mut v4_link = create_loan_body(kind_id, "EUR");
    v4_link["linked_account_id"] = json!(Uuid::now_v7().to_string());
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &v4_link.to_string())?,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await?;

    let mut no_balance = create_loan_body(kind_id, "EUR");
    no_balance
        .as_object_mut()
        .map(|body| body.remove("current_balance"));
    let json = assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &no_balance.to_string())?,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await?;
    anyhow::ensure!(
        json["detail"]
            .as_str()
            .is_some_and(|d| d.contains("current_balance")),
        "body {json}"
    );

    let mut v7_kind = create_loan_body(kind_id, "EUR");
    v7_kind["loan_kind_id"] = json!(Uuid::now_v7().to_string());
    assert_problem(
        app,
        post_req("/loans", uid, &fid, &v7_kind.to_string())?,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await?;
    Ok(())
}

async fn assert_rejected_put_json(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
    loan_id: LoanId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let path = format!("/loans/{loan_id}");
    let mut put_immutable = update_loan_body(kind_id, "paused");
    put_immutable["opened_date"] = json!("2025-01-01");
    assert_problem(
        app.clone(),
        put_req(&path, uid, &fid, &put_immutable.to_string())?,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await?;

    let mut put_link = update_loan_body(kind_id, "paused");
    put_link["linked_account_id"] = json!(Uuid::new_v4().to_string());
    assert_problem(
        app,
        put_req(&path, uid, &fid, &put_link.to_string())?,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await?;
    Ok(())
}

async fn assert_kind_errors(
    app: Router,
    fx: &RoleMatrixFixture,
    foreign_kind: LoanKindId,
    del_kind: LoanKindId,
    active_id: LoanId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let foreign_body = create_loan_body(foreign_kind, "EUR").to_string();
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &foreign_body)?,
        StatusCode::NOT_FOUND,
        "LOAN_KIND_NOT_FOUND",
    )
    .await?;
    let del_post = create_loan_body(del_kind, "EUR").to_string();
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &del_post)?,
        StatusCode::GONE,
        "LOAN_KIND_DELETED",
    )
    .await?;
    let del_put = update_loan_body(del_kind, "paused").to_string();
    assert_problem(
        app,
        put_req(&format!("/loans/{active_id}"), uid, &fid, &del_put)?,
        StatusCode::GONE,
        "LOAN_KIND_DELETED",
    )
    .await?;
    Ok(())
}

async fn assert_status_transition_errors(
    app: Router,
    fx: &RoleMatrixFixture,
    sys_kind: LoanKindId,
    active_id: LoanId,
    paid_off_id: LoanId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let to_paid = update_loan_body(sys_kind, "paid_off").to_string();
    let from_paid = update_loan_body(sys_kind, "active").to_string();
    for (loan_id, body) in [(active_id, &to_paid), (paid_off_id, &from_paid)] {
        assert_problem(
            app.clone(),
            put_req(&format!("/loans/{loan_id}"), uid, &fid, body)?,
            StatusCode::CONFLICT,
            "INVALID_STATUS_TRANSITION",
        )
        .await?;
    }
    // LN-08 (IMP-10): PaidOff -> PaidOff field edits are allowed.
    let (status, _, json) = send_json(
        app,
        put_req(&format!("/loans/{paid_off_id}"), uid, &fid, &to_paid)?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["status"], "paid_off");
    assert_eq!(json["name"], "Refinanced Mortgage");
    Ok(())
}

async fn assert_currency_mismatch_errors(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
    loan_id: LoanId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    let mut mismatch = create_loan_body(kind_id, "EUR");
    mismatch["current_balance"] = json!({"amount": "100.00", "currency": "MDL"});
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &mismatch.to_string())?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CURRENCY_MISMATCH",
    )
    .await?;

    let mut put_mismatch = update_loan_body(kind_id, "active");
    put_mismatch["monthly_payment"] = json!({"amount": "200.00", "currency": "MDL"});
    assert_problem(
        app,
        put_req(
            &format!("/loans/{loan_id}"),
            uid,
            &fid,
            &put_mismatch.to_string(),
        )?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CURRENCY_MISMATCH",
    )
    .await?;
    Ok(())
}

async fn assert_negative_and_zero_money_errors(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;
    for bad_amount in ["-0.01", "0.00"] {
        let mut bad_bal = create_loan_body(kind_id, "EUR");
        bad_bal["current_balance"] = json!({"amount": bad_amount, "currency": "EUR"});
        assert_problem(
            app.clone(),
            post_req("/loans", uid, &fid, &bad_bal.to_string())?,
            StatusCode::UNPROCESSABLE_ENTITY,
            "NON_POSITIVE_AMOUNT",
        )
        .await?;
    }

    let mut zero_principal = create_loan_body(kind_id, "EUR");
    zero_principal["principal"] = json!({"amount": "0.00", "currency": "EUR"});
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &zero_principal.to_string())?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "NON_POSITIVE_AMOUNT",
    )
    .await?;

    let mut capitalized = create_loan_body(kind_id, "EUR");
    capitalized["current_balance"] = json!({"amount": "12500.00", "currency": "EUR"});
    let (status, _, created) = send_json(
        app,
        post_req("/loans", uid, &fid, &capitalized.to_string())?,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["current_balance"]["amount"], "12500.00");
    Ok(())
}

async fn assert_deleted_put_returns_410(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
    deleted_id: LoanId,
) -> anyhow::Result<()> {
    let body = update_loan_body(kind_id, "active").to_string();
    assert_problem(
        app,
        put_req(
            &format!("/loans/{deleted_id}"),
            fx.owner.user_id,
            &fx.family_header(),
            &body,
        )?,
        StatusCode::GONE,
        "LOAN_DELETED",
    )
    .await?;
    Ok(())
}

async fn assert_rate_and_name_errors(
    app: Router,
    fx: &RoleMatrixFixture,
    kind_id: LoanKindId,
) -> anyhow::Result<()> {
    let fid = fx.family_header();
    let uid = fx.owner.user_id;

    let mut bad_rate = create_loan_body(kind_id, "EUR");
    bad_rate["annual_interest_rate_percent"] = json!("1000");
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &bad_rate.to_string())?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_INTEREST_RATE",
    )
    .await?;

    let mut bad_name = create_loan_body(kind_id, "EUR");
    bad_name["name"] = json!("   ");
    assert_problem(
        app.clone(),
        post_req("/loans", uid, &fid, &bad_name.to_string())?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_LOAN_NAME",
    )
    .await?;

    let mut bad_lender = create_loan_body(kind_id, "EUR");
    bad_lender["lender"] = json!("Bank\nCorp");
    assert_problem(
        app,
        post_req("/loans", uid, &fid, &bad_lender.to_string())?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_LENDER_NAME",
    )
    .await?;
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

fn sample_loan(
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
    name: &str,
    status: LoanStatus,
    deleted_at: Option<DateTime<Utc>>,
) -> Loan {
    let eur = CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!());
    let d = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap_or(NaiveDate::MIN);
    Loan::reconstitute(LoanParams {
        id: LoanId::new_v4(),
        family_id,
        name: LoanName::try_new(name).unwrap_or_else(|_| unreachable!()),
        lender: Some(LenderName::try_new("maib").unwrap_or_else(|_| unreachable!())),
        loan_kind_id,
        linked_account_id: None,
        principal: PositiveMoney::new(dec!(10000.00), eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        current_balance: NonNegativeMoney::new(dec!(7500.00), eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        annual_interest_rate: AnnualInterestRate::from_percent_str("24.99")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: PositiveMoney::new(dec!(250.00), eur).unwrap_or_else(|_| unreachable!()),
        next_payment_date: d,
        payment_due_day: 15,
        opened_date: d,
        expected_payoff_date: None,
        status,
        created_at: DateTime::UNIX_EPOCH,
        deleted_at,
    })
}
