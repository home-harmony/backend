//! Layer 2b Axum `oneshot()` tests for loan-bound insurance integration in `debt_planner_service`
//! (`LN-59`, `LN-60`, `LN-61`, `LN-62`, `LN-66`; Sprint 6 B2).

mod common;

use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use axum::{Router, http::StatusCode};
use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use common::{
    FakeExchangeRateReader, InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader,
    RoleMatrixFixture, TestActor, get_req, post_req, seed_system_kind, send_json,
};
use domain::{
    accounts::AccountKind,
    debt::{
        AnnualInterestRate, LinkedObligationsReader, Loan, LoanKind, LoanName, LoanStatus,
        NoBudgetSurplusReader, RegisterLoanParams, UpdateLoanParams,
    },
    errors::DomainError,
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, LoanId, NonNegativeMoney, PositiveMoney,
        Role,
    },
};
use infrastructure::events::SpyPublisher;

const GENERATE: &str = "/loans/repayment-plan/generate";
const STORED_PLAN: &str = "/loans/repayment-plan?strategy=avalanche";

/// Mutable, counting fake [`LinkedObligationsReader`] for `LN-59..62` and `LN-66`.
#[derive(Default)]
struct CountingObligationsReader {
    obligations: Mutex<HashMap<LoanId, NonNegativeMoney>>,
    counts: Mutex<HashMap<LoanId, u32>>,
    obligations_calls: AtomicUsize,
    counts_calls: AtomicUsize,
    last_family_id: Mutex<Option<FamilyId>>,
}

impl CountingObligationsReader {
    async fn set_obligation(&self, loan_id: LoanId, amount: Decimal, currency: &str) -> Result<()> {
        let money = NonNegativeMoney::new(amount, CurrencyCode::try_new(currency)?)?;
        self.obligations.lock().await.insert(loan_id, money);
        Ok(())
    }

    async fn remove_obligation(&self, loan_id: LoanId) {
        self.obligations.lock().await.remove(&loan_id);
    }

    async fn set_count(&self, loan_id: LoanId, count: u32) {
        self.counts.lock().await.insert(loan_id, count);
    }

    fn obligations_calls(&self) -> usize {
        self.obligations_calls.load(Ordering::SeqCst)
    }

    fn counts_calls(&self) -> usize {
        self.counts_calls.load(Ordering::SeqCst)
    }

    fn reset_calls(&self) {
        self.obligations_calls.store(0, Ordering::SeqCst);
        self.counts_calls.store(0, Ordering::SeqCst);
    }
}

impl LinkedObligationsReader for CountingObligationsReader {
    async fn obligations_by_loan(
        &self,
        family_id: FamilyId,
    ) -> Result<HashMap<LoanId, NonNegativeMoney>, DomainError> {
        self.obligations_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_family_id.lock().await = Some(family_id);
        Ok(self.obligations.lock().await.clone())
    }

    async fn linked_insurance_counts(
        &self,
        family_id: FamilyId,
    ) -> Result<HashMap<LoanId, u32>, DomainError> {
        self.counts_calls.fetch_add(1, Ordering::SeqCst);
        *self.last_family_id.lock().await = Some(family_id);
        Ok(self.counts.lock().await.clone())
    }
}

fn owner_actor(fx: &RoleMatrixFixture) -> FamilyActor {
    FamilyActor::new(fx.owner.member_id, Role::Owner, &[])
}

fn make_loan(
    fx: &RoleMatrixFixture,
    kind: &LoanKind,
    name: &str,
    currency: &str,
    balance: Decimal,
    rate_percent: &str,
    monthly_payment: Decimal,
) -> Result<Loan> {
    let code = CurrencyCode::try_new(currency)?;
    let (loan, _) = Loan::register_at(
        RegisterLoanParams {
            family_id: fx.family_id,
            actor: owner_actor(fx),
            name: LoanName::try_new(name)?,
            lender: None,
            principal: PositiveMoney::new(balance, code.clone())?,
            current_balance: Some(PositiveMoney::new(balance, code.clone())?),
            annual_interest_rate: AnnualInterestRate::from_percent_str(rate_percent)?,
            monthly_payment: PositiveMoney::new(monthly_payment, code)?,
            next_payment_date: NaiveDate::from_ymd_opt(2027, 1, 15).unwrap_or(NaiveDate::MIN),
            payment_due_day: Some(15),
            opened_date: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap_or(NaiveDate::MIN),
            expected_payoff_date: None,
        },
        kind,
        Utc::now(),
    )?;
    Ok(loan)
}

fn build_app(
    kind: LoanKind,
    loan_repo: Arc<InMemoryLoanRepo>,
    membership: Arc<InMemoryMembershipReader>,
    rates: Arc<FakeExchangeRateReader>,
    obligations: Arc<CountingObligationsReader>,
) -> Router {
    debt_planner_service::build_router(debt_planner_service::AppState::new(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![kind])),
        loan_repo,
        membership,
        rates,
        obligations,
        Arc::new(NoBudgetSurplusReader),
        Arc::new(SpyPublisher::new()),
    ))
}

#[tokio::test]
async fn ln_59_plan_reduces_balance_by_monthly_payment_only_and_reports_debt_service_cost()
-> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    // L1: 10000.00 EUR, 12%, monthly_payment 250.00 EUR; Insurance set S adds 108.33 EUR -> 358.33.
    let l1 = make_loan(&fx, &kind, "L1", "EUR", dec!(10000.00), "12", dec!(250.00))?;
    let l1_id = l1.id();

    let obligations = Arc::new(CountingObligationsReader::default());
    obligations
        .set_obligation(l1_id, dec!(108.33), "EUR")
        .await?;
    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        l1.clone(),
        kind.name().clone(),
    )]));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let rates = Arc::new(FakeExchangeRateReader::default());

    let body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "EUR" }
    });
    let app = build_app(
        kind.clone(),
        loan_repo.clone(),
        membership.clone(),
        rates.clone(),
        obligations.clone(),
    );
    let (status, _, with_ins): (StatusCode, _, Value) = send_json(
        app,
        post_req(
            GENERATE,
            fx.owner.user_id,
            &fx.family_header(),
            &body.to_string(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{with_ins}");

    // Month 1: interest 100.00, payment 250.00 (not 358.33), ending balance 9850.00.
    let m1 = &with_ins["projections"][0]["loans"][0];
    assert_eq!(m1["interest"]["amount"], "100.00");
    assert_eq!(m1["payment"]["amount"], "250.00");
    assert_eq!(m1["ending_balance"]["amount"], "9850.00");
    assert_eq!(with_ins["summary"], with_ins["baseline"]);
    assert_eq!(
        with_ins["loan_summaries"][0]["debt_service_cost"],
        json!({ "amount": "358.33", "currency": "EUR" })
    );

    // Without linked insurance, projection is identical and debt_service_cost is 250.00 EUR.
    obligations.remove_obligation(l1_id).await;
    let app = build_app(kind, loan_repo, membership, rates, obligations);
    let (status, _, without_ins): (StatusCode, _, Value) = send_json(
        app,
        post_req(
            GENERATE,
            fx.owner.user_id,
            &fx.family_header(),
            &body.to_string(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(without_ins["projections"], with_ins["projections"]);
    assert_eq!(
        without_ins["loan_summaries"][0]["debt_service_cost"],
        json!({ "amount": "250.00", "currency": "EUR" })
    );
    Ok(())
}

#[tokio::test]
async fn ln_60_generate_and_get_stored_plan_read_obligations_once_per_request() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let owner = owner_actor(&fx);
    let l1 = make_loan(&fx, &kind, "L1", "EUR", dec!(1000.00), "10", dec!(100.00))?;
    let l2 = make_loan(&fx, &kind, "L2", "EUR", dec!(2000.00), "12", dec!(150.00))?;
    let l3 = make_loan(&fx, &kind, "L3", "EUR", dec!(3000.00), "14", dec!(200.00))?;
    let mut l4 = make_loan(&fx, &kind, "L4", "EUR", dec!(4000.00), "15", dec!(250.00))?;
    l4.update_at(
        UpdateLoanParams {
            actor: owner,
            name: l4.name().clone(),
            lender: None,
            annual_interest_rate: l4.annual_interest_rate(),
            monthly_payment: l4.monthly_payment().clone(),
            next_payment_date: l4.next_payment_date(),
            payment_due_day: Some(l4.payment_due_day()),
            expected_payoff_date: None,
            status: LoanStatus::Paused,
            current_balance: None,
        },
        &kind,
        Utc::now(),
    )?;

    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (l1, kind.name().clone()),
        (l2, kind.name().clone()),
        (l3, kind.name().clone()),
        (l4, kind.name().clone()),
    ]));
    let obligations = Arc::new(CountingObligationsReader::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let rates = Arc::new(FakeExchangeRateReader::default());

    let body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "EUR" }
    });
    let app = build_app(
        kind.clone(),
        loan_repo.clone(),
        membership.clone(),
        rates.clone(),
        obligations.clone(),
    );
    let (status, _, _): (StatusCode, _, Value) = send_json(
        app,
        post_req(
            GENERATE,
            fx.owner.user_id,
            &fx.family_header(),
            &body.to_string(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(obligations.obligations_calls(), 1);
    assert_eq!(*obligations.last_family_id.lock().await, Some(fx.family_id));

    obligations.reset_calls();
    let app = build_app(kind, loan_repo, membership, rates, obligations.clone());
    let (status, _, _): (StatusCode, _, Value) = send_json(
        app,
        get_req(STORED_PLAN, fx.owner.user_id, &fx.family_header())?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(obligations.obligations_calls(), 1);
    assert_eq!(*obligations.last_family_id.lock().await, Some(fx.family_id));
    Ok(())
}

#[tokio::test]
async fn ln_61_cross_currency_plan_converts_monthly_payment_and_debt_service_cost_half_even()
-> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let l1 = make_loan(
        &fx,
        &kind,
        "L1 EUR",
        "EUR",
        dec!(10000.00),
        "12",
        dec!(250.00),
    )?;
    let l1_id = l1.id();

    let obligations = Arc::new(CountingObligationsReader::default());
    // 250.00 + 108.33 = 358.33 EUR; 358.33 * 19.50 = 6987.435 -> half-even 6987.44 MDL.
    obligations
        .set_obligation(l1_id, dec!(108.33), "EUR")
        .await?;
    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![(
        l1,
        kind.name().clone(),
    )]));
    let membership = Arc::new(InMemoryMembershipReader::with_home_currency(&fx, "MDL")?);
    let rates = Arc::new(FakeExchangeRateReader::default());
    rates.set_rate("MDL", "EUR", dec!(19.50)).await;

    let body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "MDL" }
    });
    let app = build_app(kind, loan_repo, membership, rates, obligations);
    let (status, _, plan): (StatusCode, _, Value) = send_json(
        app,
        post_req(
            GENERATE,
            fx.owner.user_id,
            &fx.family_header(),
            &body.to_string(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(plan["plan_currency"], "MDL");
    // Minimum applied to balance = 250.00 * 19.50 = 4875.00 MDL.
    assert_eq!(
        plan["projections"][0]["loans"][0]["payment"]["amount"],
        "4875.00"
    );
    // Reported debt_service_cost = round_half_even(358.33 * 19.50, 2) = 6987.44 MDL.
    assert_eq!(
        plan["loan_summaries"][0]["debt_service_cost"],
        json!({ "amount": "6987.44", "currency": "MDL" })
    );
    Ok(())
}

#[tokio::test]
async fn ln_62_stored_plan_staleness_tracks_linked_insurance_changes_only() -> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let l1 = make_loan(&fx, &kind, "L1", "EUR", dec!(10000.00), "12", dec!(250.00))?;
    let l2 = make_loan(&fx, &kind, "L2", "EUR", dec!(5000.00), "10", dec!(150.00))?;
    let (l1_id, l2_id) = (l1.id(), l2.id());

    let obligations = Arc::new(CountingObligationsReader::default());
    // Insurance set S: L1 -> 108.33 (I1 25.00 + I2 83.33), L2 -> 100.00 (I6 100.00 + I5 irregular 0).
    obligations
        .set_obligation(l1_id, dec!(108.33), "EUR")
        .await?;
    obligations
        .set_obligation(l2_id, dec!(100.00), "EUR")
        .await?;

    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans(vec![
        (l1, kind.name().clone()),
        (l2, kind.name().clone()),
    ]));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let rates = Arc::new(FakeExchangeRateReader::default());

    let gen_body = json!({
        "strategy": "avalanche",
        "extra_budget": { "amount": "0.00", "currency": "EUR" }
    });
    let app = build_app(
        kind.clone(),
        loan_repo.clone(),
        membership.clone(),
        rates.clone(),
        obligations.clone(),
    );
    let (status, _, initial): (StatusCode, _, Value) = send_json(
        app,
        post_req(
            GENERATE,
            fx.owner.user_id,
            &fx.family_header(),
            &gen_body.to_string(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["is_stale"], false);
    let orig_projections = initial["projections"].clone();

    let owner_id = fx.owner.user_id;
    let family_header = fx.family_header();
    let fetch_stored = || {
        let app = build_app(
            kind.clone(),
            loan_repo.clone(),
            membership.clone(),
            rates.clone(),
            obligations.clone(),
        );
        let header = family_header.clone();
        async move {
            let (status, _, body): (StatusCode, _, Value) =
                send_json(app, get_req(STORED_PLAN, owner_id, &header)?).await?;
            assert_eq!(status, StatusCode::OK);
            Ok::<Value, anyhow::Error>(body)
        }
    };

    // (a) I1 changed from 25.00 to 30.00 -> L1 obligation becomes 113.33 -> is_stale: true.
    obligations
        .set_obligation(l1_id, dec!(113.33), "EUR")
        .await?;
    let a = fetch_stored().await?;
    assert_eq!(a["is_stale"], true);
    assert_eq!(a["projections"], orig_projections);

    // (b) I2 deactivated -> L1 obligation becomes 25.00 -> is_stale: true.
    obligations
        .set_obligation(l1_id, dec!(25.00), "EUR")
        .await?;
    let b = fetch_stored().await?;
    assert_eq!(b["is_stale"], true);
    assert_eq!(b["projections"], orig_projections);

    // (c) I1 soft-deleted (no linked insurance left on L1) -> is_stale: true.
    obligations.remove_obligation(l1_id).await;
    let c = fetch_stored().await?;
    assert_eq!(c["is_stale"], true);
    assert_eq!(c["projections"], orig_projections);

    // (d) & (e) Unlinked recurring added or irregular I5 changed -> obligations unchanged -> fresh.
    obligations
        .set_obligation(l1_id, dec!(108.33), "EUR")
        .await?;
    let d_e = fetch_stored().await?;
    assert_eq!(d_e["is_stale"], false);
    assert_eq!(d_e["projections"], orig_projections);
    Ok(())
}

#[tokio::test]
async fn ln_66_loan_endpoints_report_linked_insurance_count_including_after_payoff_and_for_guest()
-> Result<()> {
    let fx = RoleMatrixFixture::new();
    let kind = seed_system_kind("personal_loan", "Personal Loan", 1)?;
    let l1 = make_loan(&fx, &kind, "L1", "EUR", dec!(1000.00), "12", dec!(250.00))?;
    let l3 = make_loan(&fx, &kind, "L3", "EUR", dec!(2000.00), "10", dec!(150.00))?;
    let (l1_id, l3_id) = (l1.id(), l3.id());

    let payer = AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: fx.owner.member_id,
        kind: AccountKind::BankAccount,
        currency: CurrencyCode::try_new("EUR")?,
        is_deleted: false,
    };
    let loan_repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(l1, kind.name().clone()), (l3, kind.name().clone())],
        vec![(fx.family_id, payer.clone())],
    ));

    let obligations = Arc::new(CountingObligationsReader::default());
    // Insurance set S: L1 has 2 active linked insurances (I1, I2); L3 has 0.
    obligations.set_count(l1_id, 2).await;

    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let rates = Arc::new(FakeExchangeRateReader::default());

    let check_counts = |actor: &TestActor| {
        let app_list = build_app(
            kind.clone(),
            loan_repo.clone(),
            membership.clone(),
            rates.clone(),
            obligations.clone(),
        );
        let app_l1 = build_app(
            kind.clone(),
            loan_repo.clone(),
            membership.clone(),
            rates.clone(),
            obligations.clone(),
        );
        let app_l3 = build_app(
            kind.clone(),
            loan_repo.clone(),
            membership.clone(),
            rates.clone(),
            obligations.clone(),
        );
        let user_id = actor.user_id;
        let header = fx.family_header();
        let obligations = obligations.clone();
        async move {
            obligations.reset_calls();
            let (status, _, list): (StatusCode, _, Value) =
                send_json(app_list, get_req("/loans", user_id, &header)?).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(obligations.counts_calls(), 1, "one batch query per family");
            let items = list["items"].as_array().cloned().unwrap_or_default();
            let count_of = |id: LoanId| {
                items
                    .iter()
                    .find(|item| item["id"] == id.to_string())
                    .and_then(|item| item["linked_insurance_count"].as_u64())
            };
            assert_eq!(count_of(l1_id), Some(2));
            assert_eq!(count_of(l3_id), Some(0));

            let (status, _, d1): (StatusCode, _, Value) = send_json(
                app_l1,
                get_req(&format!("/loans/{l1_id}"), user_id, &header)?,
            )
            .await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(d1["linked_insurance_count"], 2);

            let (status, _, d3): (StatusCode, _, Value) = send_json(
                app_l3,
                get_req(&format!("/loans/{l3_id}"), user_id, &header)?,
            )
            .await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(d3["linked_insurance_count"], 0);
            Ok::<(), anyhow::Error>(())
        }
    };

    // Owner and Guest([ViewLoans]) (without ViewRecurring) both see the counts.
    check_counts(&fx.owner).await?;
    check_counts(&fx.guest_view_loans).await?;

    // Pay off L1; its count stays 2 and status is paid_off.
    let payoff_body = json!({
        "amount": { "amount": "1010.00", "currency": "EUR" },
        "principal_portion": { "amount": "1000.00", "currency": "EUR" },
        "interest_portion": { "amount": "10.00", "currency": "EUR" },
        "paid_date": "2026-12-15",
        "source_account_id": payer.account_id,
        "purpose": "installment",
        "idempotency_key": Uuid::new_v4()
    });
    let app = build_app(
        kind.clone(),
        loan_repo.clone(),
        membership.clone(),
        rates.clone(),
        obligations.clone(),
    );
    let (status, _, _): (StatusCode, _, Value) = send_json(
        app,
        post_req(
            &format!("/loans/{l1_id}/payments"),
            fx.owner.user_id,
            &fx.family_header(),
            &payoff_body.to_string(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);

    let app = build_app(kind, loan_repo, membership, rates, obligations);
    let (status, _, d1): (StatusCode, _, Value) = send_json(
        app,
        get_req(
            &format!("/loans/{l1_id}"),
            fx.owner.user_id,
            &fx.family_header(),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(d1["status"], "paid_off");
    assert_eq!(d1["linked_insurance_count"], 2);
    Ok(())
}
