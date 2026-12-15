//! Layer 2b Axum `oneshot()` integration tests for `POST /loans/repayment-plan/generate`
//! (`LN-44`, `LN-45`, Slice B8).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    FakeExchangeRateReader, InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader,
    RoleMatrixFixture, TestActor, assert_problem, default_rate_date, post_req, seed_system_kind,
    send_json, test_app_with_loans, test_app_with_rates,
};
use domain::{
    accounts::AccountKind,
    debt::{
        AnnualInterestRate, Loan, LoanKind, LoanName, LoanStatus, RegisterLoanParams,
        UpdateLoanParams,
    },
    ledger::AccountAccess,
    shared_kernel::{AccountId, CurrencyCode, FamilyActor, FamilyId, MemberId, PositiveMoney},
};
use infrastructure::events::SpyPublisher;

#[tokio::test]
async fn ln_44_post_generate_repayment_plan_computes_recomputes_and_checks_currency() -> Result<()>
{
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let kind_name = kind.name().clone();
    let owner = to_family_actor(&fx.owner);

    let loan1 = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Card A",
        "EUR",
        dec!(250.00),
        dec!(250.00),
        "0",
        dec!(100.00),
    )?;
    let loan2 = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Auto Loan",
        "EUR",
        dec!(1000.00),
        dec!(1000.00),
        "12",
        dec!(100.00),
    )?;

    let eur_acct = eur_account(fx.owner.member_id)?;
    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![
            (loan1.clone(), kind_name.clone()),
            (loan2.clone(), kind_name),
        ],
        vec![(fx.family_id, eur_acct.clone())],
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app_with_loans(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind])),
        Arc::clone(&loan_repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let req_body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "200.00", "currency": "EUR" }
    });
    let req = post_req(
        "/loans/repayment-plan/generate",
        fx.guest_view_loans.user_id,
        &fx.family_header(),
        &req_body.to_string(),
    )?;
    let (status, _, initial_json): (StatusCode, _, Value) = send_json(app.clone(), req).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial_json["strategy"], "avalanche");
    assert_eq!(initial_json["plan_currency"], "EUR");
    assert!(
        initial_json["baseline"]["months"].as_u64() > initial_json["summary"]["months"].as_u64()
    );
    assert!(
        initial_json["excluded_loans"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    assert!(
        spy.events().await.is_empty(),
        "LN-44: generating a plan emits 0 events"
    );
    assert_eq!(loan_repo.plan_count().await, 1, "LN-44: one row per call");

    let initial_months = initial_json["summary"]["months"].as_u64().unwrap_or(0);
    let initial_first_balance = initial_json["projections"][0]["total_remaining_balance"]["amount"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    // Record a payment against loan1 -> recomputing plan must reflect updated balance.
    let pay_body = json!({
        "amount": { "amount": "200.00", "currency": "EUR" },
        "principal_portion": { "amount": "200.00", "currency": "EUR" },
        "interest_portion": { "amount": "0.00", "currency": "EUR" },
        "paid_date": "2026-12-05",
        "source_account_id": eur_acct.account_id,
        "purpose": "extra",
        "idempotency_key": Uuid::new_v4()
    });
    let pay_req = post_req(
        &format!("/loans/{}/payments", loan1.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &pay_body.to_string(),
    )?;
    let (pay_status, _, _) = send_json(app.clone(), pay_req).await?;
    assert_eq!(pay_status, StatusCode::CREATED);

    let after_req = post_req(
        "/loans/repayment-plan/generate",
        fx.guest_view_loans.user_id,
        &fx.family_header(),
        &req_body.to_string(),
    )?;
    let (after_status, _, after_json) = send_json(app.clone(), after_req).await?;
    assert_eq!(after_status, StatusCode::OK);
    let after_first_balance = after_json["projections"][0]["total_remaining_balance"]["amount"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_ne!(after_first_balance, initial_first_balance);
    assert!(after_json["summary"]["months"].as_u64().unwrap_or(99) <= initial_months);
    assert_eq!(loan_repo.plan_count().await, 2, "LN-44: one row per call");

    // Mismatched extra_budget currency -> 422 CURRENCY_MISMATCH.
    let usd_body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "200.00", "currency": "USD" }
    });
    let bad_req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &usd_body.to_string(),
    )?;
    assert_problem(
        app,
        bad_req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CURRENCY_MISMATCH",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn ln_45_post_generate_repayment_plan_converts_fx_and_reports_missing_pairs() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let kind_name = kind.name().clone();
    let owner = to_family_actor(&fx.owner);

    let mdl_loan = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Local Loan",
        "MDL",
        dec!(5000.00),
        dec!(5000.00),
        "12",
        dec!(250.00),
    )?;
    let eur_loan = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Euro Loan",
        "EUR",
        dec!(100.00),
        dec!(100.00),
        "18",
        dec!(20.00),
    )?;
    let usd_loan = register_loan(
        fx.family_id,
        owner,
        &kind,
        "USD Loan",
        "USD",
        dec!(50.00),
        dec!(50.00),
        "10",
        dec!(10.00),
    )?;
    // Paused foreign GBP loan must be excluded without requiring a GBP->MDL FX rate.
    let mut paused_gbp = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Paused UK",
        "GBP",
        dec!(300.00),
        dec!(300.00),
        "5",
        dec!(50.00),
    )?;
    pause_loan(&mut paused_gbp, owner, &kind)?;

    // Foreign-family CHF loan must never leak into `fx.family_id` or require a CHF->MDL rate.
    let other_chf = register_loan(
        fx.other_family_id,
        owner,
        &kind,
        "Foreign Tenant Loan",
        "CHF",
        dec!(100.00),
        dec!(100.00),
        "5",
        dec!(20.00),
    )?;

    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (mdl_loan.clone(), kind_name.clone()),
        (eur_loan.clone(), kind_name.clone()),
        (usd_loan.clone(), kind_name.clone()),
        (paused_gbp.clone(), kind_name.clone()),
        (other_chf.clone(), kind_name),
    ]));
    let rate_reader = Arc::new(FakeExchangeRateReader::with_rates(vec![(
        "MDL",
        "EUR",
        dec!(20.00),
    )]));
    let membership = Arc::new(InMemoryMembershipReader::with_home_currency(&fx, "MDL")?);
    let app = test_app_with_rates(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind])),
        loan_repo,
        membership,
        Arc::clone(&rate_reader),
        Arc::new(SpyPublisher::new()),
    );

    let body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "500.00", "currency": "MDL" }
    });
    let missing_req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )?;
    let (status, _, problem) = send_json(app.clone(), missing_req).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem["code"], "EXCHANGE_RATE_UNAVAILABLE");
    assert_eq!(problem["missing_pairs"], json!(["USD/MDL"]));

    // A USD rate dated after today is not "today's rate" (FX-04 lookup on or before today).
    let today = chrono::Utc::now().date_naive();
    let tomorrow = today + chrono::Duration::days(1);
    rate_reader
        .set_dated_rate("MDL", "USD", dec!(99.00), tomorrow)
        .await;
    let future_req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )?;
    let (status, _, problem) = send_json(app.clone(), future_req).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem["missing_pairs"], json!(["USD/MDL"]));

    // Add USD -> MDL rate and re-run -> 200 OK with all balances/minimums converted to MDL.
    let usd_date = today - chrono::Duration::days(2);
    rate_reader
        .set_dated_rate("MDL", "USD", dec!(18.00), usd_date)
        .await;
    let ok_req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )?;
    let (ok_status, _, plan) = send_json(app, ok_req).await?;
    assert_eq!(ok_status, StatusCode::OK);
    assert_eq!(plan["plan_currency"], "MDL");

    let m1_loans = plan["projections"][0]["loans"].as_array().unwrap();
    let find_start = |id: &domain::shared_kernel::LoanId| -> String {
        m1_loans
            .iter()
            .find(|e| e["loan_id"] == id.to_string())
            .and_then(|e| e["starting_balance"]["amount"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(find_start(&eur_loan.id()), "2000.00");
    assert_eq!(find_start(&usd_loan.id()), "900.00");
    let find_pay = |id: &domain::shared_kernel::LoanId| -> String {
        m1_loans
            .iter()
            .find(|e| e["loan_id"] == id.to_string())
            .and_then(|e| e["payment"]["amount"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(find_pay(&eur_loan.id()), "900.00");
    assert_eq!(find_pay(&mdl_loan.id()), "250.00");
    assert_eq!(find_pay(&usd_loan.id()), "180.00");
    assert!(
        m1_loans
            .iter()
            .all(|e| e["loan_id"] != other_chf.id().to_string())
    );
    assert_eq!(
        plan["excluded_loans"],
        json!([{ "loan_id": paused_gbp.id(), "status": "paused" }])
    );
    // LN-45 revision (B3): every lookup is for today (UTC), and the plan names each rate's date.
    assert!(
        rate_reader
            .queried_dates()
            .await
            .iter()
            .all(|d| *d == today)
    );
    assert_eq!(
        plan["exchange_rates"],
        json!([
            { "quote_currency": "EUR", "rate": "20.00", "rate_date": default_rate_date() },
            { "quote_currency": "USD", "rate": "18.00", "rate_date": usd_date },
        ])
    );
    Ok(())
}

#[tokio::test]
async fn post_generate_repayment_plan_enforces_seven_actor_rbac_and_validation_errors() -> Result<()>
{
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let loan = register_loan(
        fx.family_id,
        to_family_actor(&fx.owner),
        &kind,
        "Unpayable Huge",
        "EUR",
        dec!(10000.00),
        dec!(10000.00),
        "36",
        dec!(100.00),
    )?;
    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        loan,
        kind.name().clone(),
    )]));
    let kind_repo = Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind]));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let app = test_app_with_loans(
        Arc::clone(&kind_repo),
        Arc::clone(&loan_repo),
        Arc::clone(&membership),
        Arc::new(SpyPublisher::new()),
    );

    let payoff_body = json!({
        "strategy": "snowball",
        "extra_budget": { "amount": "500.00", "currency": "EUR" }
    });
    for allowed_actor in [&fx.owner, &fx.member, &fx.guest_view_loans, &fx.guest_all] {
        let req = post_req(
            "/loans/repayment-plan/generate",
            allowed_actor.user_id,
            &fx.family_header(),
            &payoff_body.to_string(),
        )?;
        let (status, _, _) = send_json(app.clone(), req).await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "expected 200 for {:?}",
            allowed_actor.role
        );
    }

    for denied_actor in [&fx.child, &fx.guest_none, &fx.guest_record_any] {
        let req = post_req(
            "/loans/repayment-plan/generate",
            denied_actor.user_id,
            &fx.family_header(),
            &payoff_body.to_string(),
        )?;
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await?;
    }

    // LN-38 (IMP-15): unpayable within 600 months -> 200 with the loan reported unpaid.
    let unpayable = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "EUR" }
    });
    let req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &unpayable.to_string(),
    )?;
    let (status, _, plan): (StatusCode, _, Value) = send_json(app.clone(), req).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(plan["summary"]["payoff_month"].is_null());
    assert!(plan["loan_summaries"][0]["payoff_month"].is_null());
    assert_ne!(
        plan["loan_summaries"][0]["remaining_balance"]["amount"],
        "0.00"
    );

    // Unknown field -> 400 INVALID_JSON; negative extra_budget -> 422 NEGATIVE_AMOUNT.
    let bad_cases = [
        (
            json!({
                "strategy": "avalanche",
                "extra_budget": { "amount": "10.00", "currency": "EUR" },
                "unexpected": true
            }),
            StatusCode::BAD_REQUEST,
            "INVALID_JSON",
        ),
        (
            json!({
                "strategy": "avalanche",
                "extra_budget": { "amount": "-5.00", "currency": "EUR" }
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "NEGATIVE_AMOUNT",
        ),
    ];
    for (body, expected_status, expected_code) in bad_cases {
        let req = post_req(
            "/loans/repayment-plan/generate",
            fx.owner.user_id,
            &fx.family_header(),
            &body.to_string(),
        )?;
        assert_problem(app.clone(), req, expected_status, expected_code).await?;
    }

    // Failing repo -> masked 500 INTERNAL_ERROR.
    let failing_app = test_app_with_loans(
        kind_repo,
        Arc::new(InMemoryLoanRepo::failing("db secret host=10.0.0.1")),
        membership,
        Arc::new(SpyPublisher::new()),
    );
    let req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &payoff_body.to_string(),
    )?;
    assert_problem(
        failing_app,
        req,
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn register_loan(
    family_id: FamilyId,
    actor: FamilyActor,
    kind: &LoanKind,
    name: &str,
    currency_code: &str,
    principal: Decimal,
    balance: Decimal,
    rate_percent: &str,
    monthly: Decimal,
) -> Result<Loan> {
    let cur = CurrencyCode::try_new(currency_code)?;
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).ok_or_else(|| anyhow::anyhow!("date"))?;
    let (loan, _) = Loan::register_at(
        RegisterLoanParams {
            family_id,
            actor,
            name: LoanName::try_new(name)?,
            lender: None,
            principal: PositiveMoney::new(principal, cur.clone())?,
            current_balance: Some(PositiveMoney::new(balance, cur.clone())?),
            annual_interest_rate: AnnualInterestRate::from_percent_str(rate_percent)?,
            monthly_payment: PositiveMoney::new(monthly, cur)?,
            next_payment_date: date,
            payment_due_day: None,
            // LN-50: opened before the payments recorded through HTTP (real clock).
            opened_date: NaiveDate::from_ymd_opt(2026, 11, 1)
                .ok_or_else(|| anyhow::anyhow!("date"))?,
            expected_payoff_date: None,
        },
        kind,
        Utc::now(),
    )?;
    Ok(loan)
}

fn pause_loan(loan: &mut Loan, actor: FamilyActor, kind: &LoanKind) -> Result<()> {
    loan.update_at(
        UpdateLoanParams {
            actor,
            name: loan.name().clone(),
            lender: loan.lender().cloned(),
            annual_interest_rate: loan.annual_interest_rate(),
            monthly_payment: loan.monthly_payment().clone(),
            next_payment_date: loan.next_payment_date(),
            payment_due_day: None,
            expected_payoff_date: loan.expected_payoff_date(),
            status: LoanStatus::Paused,
            current_balance: None,
        },
        kind,
        Utc::now(),
    )?;
    Ok(())
}

fn to_family_actor(actor: &TestActor) -> FamilyActor {
    FamilyActor::new(actor.member_id, actor.role, &actor.permissions)
}

fn eur_account(owner_member_id: MemberId) -> Result<AccountAccess> {
    Ok(AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id,
        kind: AccountKind::BankAccount,
        currency: CurrencyCode::try_new("EUR")?,
        is_deleted: false,
    })
}

/// Gives every listed loan the same linked obligation (`currency`, `amount`).
struct FixedObligationsReader(CurrencyCode, Decimal, Vec<domain::shared_kernel::LoanId>);

impl domain::debt::LinkedObligationsReader for FixedObligationsReader {
    async fn obligations_by_loan(
        &self,
        _family_id: FamilyId,
    ) -> Result<
        std::collections::HashMap<
            domain::shared_kernel::LoanId,
            domain::shared_kernel::NonNegativeMoney,
        >,
        domain::errors::DomainError,
    > {
        let money = domain::shared_kernel::NonNegativeMoney::new(self.1, self.0.clone())?;
        Ok(self.2.iter().map(|id| (*id, money.clone())).collect())
    }

    async fn linked_insurance_counts(
        &self,
        _family_id: FamilyId,
    ) -> Result<
        std::collections::HashMap<domain::shared_kernel::LoanId, u32>,
        domain::errors::DomainError,
    > {
        Ok(self.2.iter().map(|id| (*id, 1)).collect())
    }
}

#[tokio::test]
async fn ln_45_fx_conversion_rounds_half_even_and_clamps_nonzero_to_one_cent() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let owner = to_family_actor(&fx.owner);
    // 2.50 MDL x 0.05 = 0.125 EUR -> half-even 0.12 (half-up would give 0.13).
    let tie = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Tie MDL",
        "MDL",
        dec!(10.00),
        dec!(2.50),
        "0",
        dec!(2.50),
    )?;
    // 0.05 MDL x 0.05 = 0.0025 EUR -> 0.00 -> clamped to 0.01.
    let tiny = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Tiny MDL",
        "MDL",
        dec!(10.00),
        dec!(0.05),
        "0",
        dec!(0.05),
    )?;
    let (tie_id, tiny_id) = (tie.id().to_string(), tiny.id().to_string());
    let rates = Arc::new(FakeExchangeRateReader::default());
    rates.set_rate("EUR", "MDL", dec!(0.05)).await;
    let app = test_app_with_rates(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind.clone()])),
        Arc::new(InMemoryLoanRepo::with_loans(vec![
            (tie, kind.name().clone()),
            (tiny, kind.name().clone()),
        ])),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        rates,
        Arc::new(SpyPublisher::new()),
    );
    let body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "EUR" }
    });
    let req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )?;
    let (status, _, plan): (StatusCode, _, Value) = send_json(app, req).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(plan["plan_currency"], "EUR");
    let month_one = plan["projections"][0]["loans"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let starting = |id: &str| {
        month_one
            .iter()
            .find(|entry| entry["loan_id"] == id)
            .map(|entry| entry["starting_balance"]["amount"].clone())
    };
    assert_eq!(starting(&tie_id), Some(json!("0.12")));
    assert_eq!(starting(&tiny_id), Some(json!("0.01")));
    Ok(())
}

#[tokio::test]
async fn post_generate_repayment_plan_preserves_4dp_and_clamps_subcent_fx_minimum() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let kind_name = kind.name().clone();
    let owner = to_family_actor(&fx.owner);

    // 4-dp balance (0.0040 EUR) would round to 0.00 if rounded via `convert_to_home`.
    let micro_eur = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Micro EUR",
        "EUR",
        dec!(1.00),
        dec!(0.0040),
        "0",
        dec!(1.00),
    )?;
    // Tiny foreign balance (0.05 MDL * 0.05 = 0.0025 EUR -> rounds to 0.00 -> clamps to 0.01 EUR).
    let tiny_mdl = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Tiny MDL",
        "MDL",
        dec!(10.00),
        dec!(0.05),
        "0",
        dec!(1.00),
    )?;
    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (micro_eur, kind_name.clone()),
        (tiny_mdl, kind_name.clone()),
    ]));
    let rates = Arc::new(FakeExchangeRateReader::default());
    rates.set_rate("EUR", "MDL", dec!(0.05)).await;
    let app = test_app_with_rates(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind.clone()])),
        loan_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        rates,
        Arc::new(SpyPublisher::new()),
    );
    let body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "EUR" }
    });
    let req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )?;
    let (status, _, payload): (StatusCode, _, Value) = send_json(app, req).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(payload["summary"]["months"], 1);

    // Mismatched currency from LinkedObligationsReader -> 422 CURRENCY_MISMATCH.
    let eur_loan = register_loan(
        fx.family_id,
        owner,
        &kind,
        "Standard EUR",
        "EUR",
        dec!(100.00),
        dec!(100.00),
        "0",
        dec!(50.00),
    )?;
    let eur_loan_id = eur_loan.id();
    let mismatch_app = debt_planner_service::build_router(debt_planner_service::AppState::new(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind])),
        Arc::new(InMemoryLoanRepo::with_loans(vec![(eur_loan, kind_name)])),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(FakeExchangeRateReader::default()),
        Arc::new(FixedObligationsReader(
            CurrencyCode::try_new("MDL")?,
            dec!(10.00),
            vec![eur_loan_id],
        )),
        Arc::new(domain::debt::NoBudgetSurplusReader),
        Arc::new(SpyPublisher::new()),
    ));
    let req = post_req(
        "/loans/repayment-plan/generate",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )?;
    assert_problem(
        mismatch_app,
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CURRENCY_MISMATCH",
    )
    .await?;
    Ok(())
}
