//! Layer 2b Axum `oneshot()` tests for stored repayment plans in `debt_planner_service`
//! (`LN-52`, `LN-54`; Sprint 5 B2): `POST /loans/repayment-plan/generate` stores every plan, and
//! `GET /loans/repayment-plan?strategy=` returns the newest one with `is_stale`. `LN-53` (the
//! hash itself) is tested in `domain/tests/ln_stored_plans.rs`.

mod common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader, RoleMatrixFixture, TestActor,
    assert_problem, get_req, post_req, seed_system_kind, send_json, test_app_with_loans,
};
use domain::{
    accounts::AccountKind,
    debt::{
        LoanKind, PlanResult, PlanSummary, PortfolioHash, RepaymentPlan, RepaymentPlanRepository,
        Strategy,
    },
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, LoanKindId, MemberId, NonNegativeMoney, SignedMoney,
    },
};
use infrastructure::events::SpyPublisher;

const PLAN: &str = "/loans/repayment-plan";
const GENERATE: &str = "/loans/repayment-plan/generate";

#[tokio::test]
async fn ln_52_generate_stores_one_plan_per_call_with_metadata_for_view_loans_callers() {
    let w = World::new();
    w.manual_loan("1200.00").await;
    w.linked_loan().await;
    let guest = &w.fx.guest_view_loans;
    let events_before = w.spy.events().await.len();

    let (status, first) = w
        .post_as(guest, GENERATE, &generate_body("avalanche"))
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, second) = w
        .post_as(guest, GENERATE, &generate_body("avalanche"))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");

    assert_eq!(w.loans.plan_count().await, 2, "one row per call");
    for body in [&first, &second] {
        assert_eq!(body["is_stale"], false);
        assert_eq!(body["strategy"], "avalanche");
        assert_eq!(body["plan_currency"], "EUR");
        assert_eq!(body["extra_budget"]["amount"], "200.00");
        assert!(body["generated_at"].is_string());
        let id = Uuid::parse_str(body["plan_id"].as_str().unwrap_or_default());
        assert_eq!(
            id.map(|u| u.get_version_num()).ok(),
            Some(7),
            "PlanId is UUID v7"
        );
    }
    assert_ne!(first["plan_id"], second["plan_id"]);
    assert_eq!(
        w.spy.events().await.len(),
        events_before,
        "storing a plan emits no events"
    );

    // The stored row: strategy, extra budget, plan currency, hash, projection.
    let stored = w
        .loans
        .find_latest_plan(w.fx.family_id, Strategy::Avalanche)
        .await
        .unwrap_or_else(fail)
        .unwrap_or_else(|| panic!("plan stored"));
    assert_eq!(
        stored.id().to_string(),
        second["plan_id"].as_str().unwrap_or_default()
    );
    assert_eq!(stored.strategy(), Strategy::Avalanche);
    assert_eq!(stored.extra_budget().amount(), dec!(200.00));
    assert_eq!(stored.plan_currency().as_str(), "EUR");
    assert_eq!(stored.portfolio_hash().as_str().len(), 64);
    assert_eq!(
        json!(stored.result().projections.len()),
        json!(second["projections"].as_array().map_or(0, Vec::len))
    );
}

#[tokio::test]
async fn ln_54_get_returns_the_newest_plan_and_flags_it_stale_only_on_non_derived_changes() {
    let w = World::new();
    let manual = w.manual_loan("1200.00").await;
    w.linked_loan().await;
    w.set_card(dec!(-300.00)).await;
    let guest = &w.fx.guest_view_loans;

    let (_, _t1) = w
        .post_as(guest, GENERATE, &generate_body("avalanche"))
        .await;
    let (status, t2) = w
        .post_as(guest, GENERATE, &generate_body("avalanche"))
        .await;
    assert_eq!(status, StatusCode::OK, "{t2}");

    // (a) right away: the plan of t2, fresh.
    let fresh = w.get_as(guest, &format!("{PLAN}?strategy=avalanche")).await;
    assert_eq!(fresh["plan_id"], t2["plan_id"]);
    assert_eq!(fresh["is_stale"], false);
    assert_eq!(fresh["projections"], t2["projections"]);
    assert_eq!(fresh["summary"], t2["summary"]);

    // (c) a card purchase on the linked card only: still fresh.
    w.set_card(dec!(-450.00)).await;
    let after_card = w.get_as(guest, &format!("{PLAN}?strategy=avalanche")).await;
    assert_eq!(after_card["is_stale"], false);

    // (b) a payment on the unlinked loan: stale, projection unchanged.
    let (status, paid) = w
        .post_as(
            &w.fx.owner,
            &format!("/loans/{manual}/payments"),
            &pay_body(&w.payer, "200.00"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{paid}");
    let stale = w.get_as(guest, &format!("{PLAN}?strategy=avalanche")).await;
    assert_eq!(stale["is_stale"], true);
    assert_eq!(stale["plan_id"], t2["plan_id"]);
    assert_eq!(stale["projections"], t2["projections"]);

    // No snowball plan stored; another family's snowball plan is never returned.
    w.loans
        .insert_plan(&foreign_plan(Strategy::Snowball))
        .await
        .unwrap_or_else(fail);
    w.problem(
        &format!("{PLAN}?strategy=snowball"),
        StatusCode::NOT_FOUND,
        "PLAN_NOT_FOUND",
    )
    .await;

    // Missing or unknown strategy: 400.
    for path in [PLAN.to_owned(), format!("{PLAN}?strategy=fastest")] {
        w.problem(&path, StatusCode::BAD_REQUEST, "INVALID_QUERY_PARAM")
            .await;
    }

    // Children have no debt access.
    let req = get_req(
        &format!("{PLAN}?strategy=avalanche"),
        w.fx.child.user_id,
        &w.fx.family_header(),
    )
    .unwrap_or_else(fail);
    assert_problem(
        w.app.clone(),
        req,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await
    .unwrap_or_else(fail);
}

// ─── Fixture ──────────────────────────────────────────────────────────────────

struct World {
    fx: RoleMatrixFixture,
    personal: LoanKind,
    cc: LoanKind,
    card: AccountAccess,
    payer: AccountAccess,
    loans: Arc<InMemoryLoanRepo>,
    spy: Arc<SpyPublisher>,
    app: Router,
}

impl World {
    fn new() -> Self {
        let fx = RoleMatrixFixture::new();
        let personal = seed_system_kind("personal_loan", "Personal Loan", 3).unwrap_or_else(fail);
        let cc = seed_system_kind("credit_card", "Credit Card", 4).unwrap_or_else(fail);
        let card = account(AccountKind::CreditCard, fx.owner.member_id);
        let payer = account(AccountKind::BankAccount, fx.owner.member_id);
        let loans = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
            Vec::new(),
            [&card, &payer]
                .into_iter()
                .map(|a| (fx.family_id, a.clone()))
                .collect(),
        ));
        let spy = Arc::new(SpyPublisher::new());
        let app = test_app_with_loans(
            Arc::new(InMemoryLoanKindRepo::with_kinds(vec![
                personal.clone(),
                cc.clone(),
            ])),
            Arc::clone(&loans),
            Arc::new(InMemoryMembershipReader::with_home_currency(&fx, "EUR").unwrap_or_else(fail)),
            Arc::clone(&spy),
        );
        Self {
            fx,
            personal,
            cc,
            card,
            payer,
            loans,
            spy,
            app,
        }
    }

    async fn set_card(&self, amount: Decimal) {
        self.loans
            .set_card_balance(
                self.fx.family_id,
                self.card.account_id,
                SignedMoney::new(amount, eur()),
            )
            .await;
    }

    async fn post_as(&self, who: &TestActor, path: &str, body: &Value) -> (StatusCode, Value) {
        let req = post_req(
            path,
            who.user_id,
            &self.fx.family_header(),
            &body.to_string(),
        )
        .unwrap_or_else(fail);
        let (status, _, json) = send_json(self.app.clone(), req).await.unwrap_or_else(fail);
        (status, json)
    }

    async fn get_as(&self, who: &TestActor, path: &str) -> Value {
        let req = get_req(path, who.user_id, &self.fx.family_header()).unwrap_or_else(fail);
        let (status, _, json) = send_json(self.app.clone(), req).await.unwrap_or_else(fail);
        assert_eq!(status, StatusCode::OK, "{json}");
        json
    }

    async fn problem(&self, path: &str, status: StatusCode, code: &str) {
        let req = get_req(
            path,
            self.fx.guest_view_loans.user_id,
            &self.fx.family_header(),
        )
        .unwrap_or_else(fail);
        assert_problem(self.app.clone(), req, status, code)
            .await
            .unwrap_or_else(fail);
    }

    /// Registers an unlinked loan and returns its id.
    async fn manual_loan(&self, balance: &str) -> String {
        let body = loan_body(self.personal.id(), Some(balance), None);
        let (status, json) = self.post_as(&self.fx.owner, "/loans", &body).await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        id_of(&json)
    }

    /// Registers a loan linked to the card (`LN-57`) and returns its id.
    async fn linked_loan(&self) -> String {
        let body = loan_body(self.cc.id(), None, Some(self.card.account_id));
        let (status, json) = self.post_as(&self.fx.owner, "/loans", &body).await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        id_of(&json)
    }
}

/// A plan stored for some other family (`LN-54` tenant isolation).
fn foreign_plan(strategy: Strategy) -> RepaymentPlan {
    let zero = NonNegativeMoney::zero(eur());
    let summary = PlanSummary {
        months: 0,
        total_interest: zero.clone(),
        payoff_month: None,
    };
    let result = PlanResult {
        exchange_rates: Vec::new(),
        strategy,
        plan_currency: eur(),
        summary: summary.clone(),
        baseline: summary,
        interest_saved: SignedMoney::zero(eur()),
        months_saved: 0,
        loan_summaries: Vec::new(),
        projections: Vec::new(),
        excluded_loans: Vec::new(),
    };
    let hash = PortfolioHash::try_from_hex(&"0".repeat(64)).unwrap_or_else(fail);
    RepaymentPlan::generate_at(
        FamilyId::new_v4(),
        zero,
        domain::debt::ExtraBudgetSource::Request,
        hash,
        result,
        Utc::now(),
    )
    .unwrap_or_else(fail)
}

fn generate_body(strategy: &str) -> Value {
    json!({
        "strategy": strategy,
        "extra_budget": { "amount": "200.00", "currency": "EUR" }
    })
}

fn loan_body(kind: LoanKindId, balance: Option<&str>, card: Option<AccountId>) -> Value {
    let mut body = json!({
        "name": "Loan",
        "loan_kind_id": kind.to_string(),
        "principal": { "amount": "5000.00", "currency": "EUR" },
        "annual_interest_rate_percent": "18.00",
        "monthly_payment": { "amount": "150.00", "currency": "EUR" },
        "next_payment_date": "2026-12-15",
        "opened_date": "2026-01-01"
    });
    if let Some(amount) = balance {
        body["current_balance"] = json!({ "amount": amount, "currency": "EUR" });
    }
    if let Some(card) = card {
        body["linked_account_id"] = json!(card.to_string());
    }
    body
}

fn pay_body(payer: &AccountAccess, amount: &str) -> Value {
    json!({
        "amount": { "amount": amount, "currency": "EUR" },
        "principal_portion": { "amount": amount, "currency": "EUR" },
        "interest_portion": { "amount": "0.00", "currency": "EUR" },
        "paid_date": Utc::now().date_naive().to_string(),
        "source_account_id": payer.account_id.to_string(),
        "purpose": "extra",
        "idempotency_key": Uuid::new_v4().to_string(),
    })
}

fn account(kind: AccountKind, owner: MemberId) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: owner,
        kind,
        currency: eur(),
        is_deleted: false,
    }
}

fn eur() -> CurrencyCode {
    CurrencyCode::try_new("EUR").unwrap_or_else(fail)
}

fn id_of(json: &Value) -> String {
    json["id"]
        .as_str()
        .unwrap_or_else(|| panic!("response has no id: {json}"))
        .to_owned()
}

fn fail<E: std::fmt::Debug, T>(err: E) -> T {
    panic!("test setup failed: {err:?}")
}
