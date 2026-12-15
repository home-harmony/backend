//! Layer 2b Axum `oneshot()` tests for Debt Planner TDS default (`LN-63`, `LN-64`, `LN-65`;
//! Sprint 6 B4).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::{Router, http::StatusCode};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use common::{
    FakeExchangeRateReader, InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader,
    RoleMatrixFixture, TestActor, get_req, post_req, seed_system_kind, send_json,
};
use debt_planner_service::{AppState, build_router};
use domain::{
    debt::{
        AnnualInterestRate, Loan, LoanKind, LoanName, RegisterLoanParams, RepaymentPlanRepository,
        Strategy, SurplusReader, SurplusSource, SurplusView, ZeroLinkedObligationsReader,
    },
    errors::DomainError,
    shared_kernel::{CurrencyCode, FamilyActor, FamilyId, PositiveMoney, Role, SignedMoney},
};
use infrastructure::events::SpyPublisher;

const GENERATE: &str = "/loans/repayment-plan/generate";
const STORED_PLAN: &str = "/loans/repayment-plan?strategy=avalanche";

#[derive(Default)]
struct FakeSurplusReader {
    response: Mutex<Option<SurplusView>>,
    recorded_dates: Mutex<Vec<(FamilyId, NaiveDate)>>,
}

impl FakeSurplusReader {
    fn with_view(view: Option<SurplusView>) -> Self {
        Self {
            response: Mutex::new(view),
            recorded_dates: Mutex::new(Vec::new()),
        }
    }

    async fn recorded(&self) -> Vec<(FamilyId, NaiveDate)> {
        self.recorded_dates.lock().await.clone()
    }
}

impl SurplusReader for FakeSurplusReader {
    async fn current_month_surplus(
        &self,
        family_id: FamilyId,
        today: NaiveDate,
    ) -> Result<Option<SurplusView>, DomainError> {
        self.recorded_dates.lock().await.push((family_id, today));
        Ok(self.response.lock().await.clone())
    }
}

fn ts(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

fn cur(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).unwrap_or_else(|e| panic!("currency {code}: {e}"))
}

fn seed_loan(fx: &RoleMatrixFixture, kind: &LoanKind) -> Result<Loan> {
    let eur = cur("EUR");
    let (loan, _) = Loan::register_at(
        RegisterLoanParams {
            family_id: fx.family_id,
            actor: FamilyActor::new(fx.owner.member_id, Role::Owner, &[]),
            name: LoanName::try_new("Car Loan")?,
            lender: None,
            principal: PositiveMoney::new(dec!(10000.00), eur.clone())?,
            current_balance: Some(PositiveMoney::new(dec!(2000.00), eur.clone())?),
            annual_interest_rate: AnnualInterestRate::from_percent_str("12")?,
            monthly_payment: PositiveMoney::new(dec!(250.00), eur)?,
            next_payment_date: NaiveDate::from_ymd_opt(2027, 1, 15).unwrap_or(NaiveDate::MIN),
            payment_due_day: Some(15),
            opened_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap_or(NaiveDate::MIN),
            expected_payoff_date: None,
        },
        kind,
        ts(2025, 1, 1, 0, 0),
    )?;
    Ok(loan)
}

fn build_app_with_surplus(
    fx: &RoleMatrixFixture,
    kind: LoanKind,
    loan_repo: Arc<InMemoryLoanRepo>,
    surplus_reader: Arc<FakeSurplusReader>,
    now: DateTime<Utc>,
) -> Router {
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(fx));
    build_router(AppState::with_clock(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind])),
        loan_repo,
        membership,
        Arc::new(FakeExchangeRateReader::default()),
        Arc::new(ZeroLinkedObligationsReader),
        surplus_reader,
        Arc::new(SpyPublisher::new()),
        Arc::new(move || now),
    ))
}

async fn post_plan(
    app: &Router,
    fx: &RoleMatrixFixture,
    actor: &TestActor,
    body: Value,
) -> (StatusCode, Value) {
    let req = post_req(
        GENERATE,
        actor.user_id,
        &fx.family_header(),
        &body.to_string(),
    )
    .unwrap_or_else(|e| panic!("build post_plan failed: {e}"));
    let (status, _, payload) = send_json(app.clone(), req)
        .await
        .unwrap_or_else(|e| panic!("send post_plan failed: {e}"));
    (status, payload)
}

async fn get_plan(app: &Router, fx: &RoleMatrixFixture, actor: &TestActor) -> (StatusCode, Value) {
    let req = get_req(STORED_PLAN, actor.user_id, &fx.family_header())
        .unwrap_or_else(|e| panic!("build get_plan failed: {e}"));
    let (status, _, payload) = send_json(app.clone(), req)
        .await
        .unwrap_or_else(|e| panic!("send get_plan failed: {e}"));
    (status, payload)
}

#[tokio::test]
async fn ln_63_omitted_extra_budget_uses_current_month_tds_and_clamps_negative_to_zero()
-> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("car_loan", "Car Loan", 1)?;
    let loan = seed_loan(&fx, &kind)?;
    let now = ts(2026, 12, 14, 9, 0);

    // (a) Active budget with positive TDS 450.00 EUR -> budget_active.
    let loan_repo_a = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        kind.name().clone(),
    )]));
    let surplus_a = Arc::new(FakeSurplusReader::with_view(Some(SurplusView {
        amount: Some(SignedMoney::new(dec!(450.00), cur("EUR"))),
        source: SurplusSource::BudgetActive,
        missing_pairs: Vec::new(),
    })));
    let app_a = build_app_with_surplus(
        &fx,
        kind.clone(),
        loan_repo_a.clone(),
        surplus_a.clone(),
        now,
    );
    let (s, body_a) = post_plan(&app_a, &fx, &fx.owner, json!({ "strategy": "avalanche" })).await;
    assert_eq!(s, StatusCode::OK, "{body_a}");
    assert_eq!(
        body_a["extra_budget"],
        json!({ "amount": "450.00", "currency": "EUR" })
    );
    assert_eq!(body_a["extra_budget_source"], "budget_active");
    // Month 1 payment = minimum 250 + extra 450 = 700.00.
    assert_eq!(
        body_a["projections"][0]["total_payment"]["amount"],
        "700.00"
    );
    assert_eq!(
        surplus_a.recorded().await,
        vec![(fx.family_id, NaiveDate::from_ymd_opt(2026, 12, 14).unwrap())]
    );
    let stored_a = loan_repo_a
        .find_latest_plan(fx.family_id, Strategy::Avalanche)
        .await?
        .expect("stored plan a");
    assert_eq!(stored_a.extra_budget().amount(), dec!(450.00));
    let (gs, get_a) = get_plan(&app_a, &fx, &fx.owner).await;
    assert_eq!(gs, StatusCode::OK);
    assert_eq!(get_a["extra_budget"], body_a["extra_budget"]);
    assert_eq!(get_a["extra_budget_source"], "budget_active");

    // (b) Draft budget with positive TDS 300.00 EUR -> budget_draft.
    let loan_repo_b = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        kind.name().clone(),
    )]));
    let surplus_b = Arc::new(FakeSurplusReader::with_view(Some(SurplusView {
        amount: Some(SignedMoney::new(dec!(300.00), cur("EUR"))),
        source: SurplusSource::BudgetDraft,
        missing_pairs: Vec::new(),
    })));
    let app_b = build_app_with_surplus(&fx, kind.clone(), loan_repo_b, surplus_b, now);
    let (s, body_b) = post_plan(&app_b, &fx, &fx.owner, json!({ "strategy": "avalanche" })).await;
    assert_eq!(s, StatusCode::OK, "{body_b}");
    assert_eq!(
        body_b["extra_budget"],
        json!({ "amount": "300.00", "currency": "EUR" })
    );
    assert_eq!(body_b["extra_budget_source"], "budget_draft");
    let (_, get_b) = get_plan(&app_b, &fx, &fx.owner).await;
    assert_eq!(get_b["extra_budget_source"], "budget_draft");

    // (c) Active budget with negative TDS -120.00 EUR -> clamped 0.00 / budget_active.
    let loan_repo_c = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan,
        kind.name().clone(),
    )]));
    let surplus_c = Arc::new(FakeSurplusReader::with_view(Some(SurplusView {
        amount: Some(SignedMoney::new(dec!(-120.00), cur("EUR"))),
        source: SurplusSource::BudgetActive,
        missing_pairs: Vec::new(),
    })));
    let app_c = build_app_with_surplus(&fx, kind, loan_repo_c, surplus_c, now);
    let (s, body_c) = post_plan(&app_c, &fx, &fx.owner, json!({ "strategy": "avalanche" })).await;
    assert_eq!(s, StatusCode::OK, "{body_c}");
    assert_eq!(
        body_c["extra_budget"],
        json!({ "amount": "0.00", "currency": "EUR" })
    );
    assert_eq!(body_c["extra_budget_source"], "budget_active");
    assert_eq!(
        body_c["projections"][0]["total_payment"]["amount"],
        "250.00"
    );
    let (_, get_c) = get_plan(&app_c, &fx, &fx.owner).await;
    assert_eq!(
        get_c["extra_budget"],
        json!({ "amount": "0.00", "currency": "EUR" })
    );
    assert_eq!(get_c["extra_budget_source"], "budget_active");
    Ok(())
}

#[tokio::test]
async fn ln_64_explicit_extra_budget_overrides_tds_and_reports_request_source() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("car_loan", "Car Loan", 1)?;
    let loan = seed_loan(&fx, &kind)?;
    let now = ts(2026, 12, 14, 9, 0);

    // (a) Active budget with TDS 450.00 EUR present: explicit 200.00 EUR & 0.00 EUR win.
    let loan_repo_a = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        kind.name().clone(),
    )]));
    let surplus_a = Arc::new(FakeSurplusReader::with_view(Some(SurplusView {
        amount: Some(SignedMoney::new(dec!(450.00), cur("EUR"))),
        source: SurplusSource::BudgetActive,
        missing_pairs: Vec::new(),
    })));
    let app_a = build_app_with_surplus(&fx, kind.clone(), loan_repo_a, surplus_a.clone(), now);
    for amount in ["200.00", "0.00"] {
        let (s, body) = post_plan(
            &app_a,
            &fx,
            &fx.owner,
            json!({ "strategy": "avalanche", "extra_budget": { "amount": amount, "currency": "EUR" } }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(
            body["extra_budget"],
            json!({ "amount": amount, "currency": "EUR" })
        );
        assert_eq!(body["extra_budget_source"], "request");
    }
    assert!(surplus_a.recorded().await.is_empty());

    // (b) No budget present: explicit 200.00 EUR & 0.00 EUR succeed with source request.
    let loan_repo_b = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan,
        kind.name().clone(),
    )]));
    let app_b = build_app_with_surplus(
        &fx,
        kind,
        loan_repo_b,
        Arc::new(FakeSurplusReader::with_view(None)),
        now,
    );
    for amount in ["200.00", "0.00"] {
        let (s, body) = post_plan(
            &app_b,
            &fx,
            &fx.owner,
            json!({ "strategy": "avalanche", "extra_budget": { "amount": amount, "currency": "EUR" } }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(
            body["extra_budget"],
            json!({ "amount": amount, "currency": "EUR" })
        );
        assert_eq!(body["extra_budget_source"], "request");
    }
    Ok(())
}

#[tokio::test]
async fn ln_65_missing_or_incomplete_tds_returns_422_extra_budget_required() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("car_loan", "Car Loan", 1)?;
    let loan = seed_loan(&fx, &kind)?;

    // (a) No budget at 2026-12-14 -> 422 EXTRA_BUDGET_REQUIRED, missing_pairs [].
    let repo_a = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        kind.name().clone(),
    )]));
    let app_a = build_app_with_surplus(
        &fx,
        kind.clone(),
        repo_a.clone(),
        Arc::new(FakeSurplusReader::with_view(None)),
        ts(2026, 12, 14, 9, 0),
    );
    let (s, err_a) = post_plan(&app_a, &fx, &fx.owner, json!({ "strategy": "avalanche" })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err_a}");
    assert_eq!(err_a["code"], "EXTRA_BUDGET_REQUIRED");
    assert_eq!(err_a["missing_pairs"], json!([]));
    assert!(
        repo_a
            .find_latest_plan(fx.family_id, Strategy::Avalanche)
            .await?
            .is_none()
    );

    // (b) 2027-01-01T00:30:00Z -> SurplusReader is queried for 2027-01-01; no 2027-01 budget -> 422.
    let repo_b = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan.clone(),
        kind.name().clone(),
    )]));
    let surplus_b = Arc::new(FakeSurplusReader::with_view(None));
    let app_b = build_app_with_surplus(
        &fx,
        kind.clone(),
        repo_b.clone(),
        surplus_b.clone(),
        ts(2027, 1, 1, 0, 30),
    );
    let (s, err_b) = post_plan(&app_b, &fx, &fx.owner, json!({ "strategy": "avalanche" })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err_b}");
    assert_eq!(err_b["code"], "EXTRA_BUDGET_REQUIRED");
    assert_eq!(err_b["missing_pairs"], json!([]));
    assert_eq!(
        surplus_b.recorded().await,
        vec![(fx.family_id, NaiveDate::from_ymd_opt(2027, 1, 1).unwrap())]
    );
    assert!(
        repo_b
            .find_latest_plan(fx.family_id, Strategy::Avalanche)
            .await?
            .is_none()
    );

    // (c) explicit `"extra_budget": null` is treated as absent -> same 422 EXTRA_BUDGET_REQUIRED.
    let (s, err_c) = post_plan(
        &app_a,
        &fx,
        &fx.owner,
        json!({ "strategy": "avalanche", "extra_budget": null }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err_c}");
    assert_eq!(err_c["code"], "EXTRA_BUDGET_REQUIRED");
    assert_eq!(err_c["missing_pairs"], json!([]));

    // (d) Budget active in MDL, TDS null due to missing USD/MDL rate -> missing_pairs ["USD/MDL"].
    let mdl_membership = InMemoryMembershipReader::with_home_currency(&fx, "MDL")?;
    let repo_d = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan,
        kind.name().clone(),
    )]));
    let surplus_d = Arc::new(FakeSurplusReader::with_view(Some(SurplusView {
        amount: None,
        source: SurplusSource::BudgetActive,
        missing_pairs: vec!["USD/MDL".to_owned()],
    })));
    let now_d = ts(2026, 12, 14, 9, 0);
    let app_d = build_router(AppState::with_clock(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind])),
        repo_d.clone(),
        Arc::new(mdl_membership),
        Arc::new(FakeExchangeRateReader::default()),
        Arc::new(ZeroLinkedObligationsReader),
        surplus_d,
        Arc::new(SpyPublisher::new()),
        Arc::new(move || now_d),
    ));
    let (s, err_d) = post_plan(&app_d, &fx, &fx.owner, json!({ "strategy": "avalanche" })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{err_d}");
    assert_eq!(err_d["code"], "EXTRA_BUDGET_REQUIRED");
    assert_eq!(err_d["missing_pairs"], json!(["USD/MDL"]));
    assert!(
        repo_d
            .find_latest_plan(fx.family_id, Strategy::Avalanche)
            .await?
            .is_none()
    );
    Ok(())
}
