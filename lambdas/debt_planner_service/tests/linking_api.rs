//! Layer 2b Axum `oneshot()` tests for credit-card linking in `debt_planner_service`
//! (`LN-22`..`LN-27`, `LN-57`; ADR-0014 revision 2026-12-10): `POST /loans/{id}/link`,
//! `POST /loans/{id}/unlink`, `POST /loans` with `linked_account_id`, derived balances on reads
//! and plans, and linked payments.

mod common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader, RoleMatrixFixture,
    assert_problem, delete_req, get_req, post_req, put_req, seed_system_kind, send, send_json,
    test_app_with_loans,
};
use domain::{
    accounts::AccountKind,
    debt::{DebtEvent, LoanKind},
    events::DomainEvent,
    ledger::AccountAccess,
    shared_kernel::{AccountId, CurrencyCode, LoanKindId, MemberId, SignedMoney},
};
use infrastructure::events::SpyPublisher;

struct World {
    fx: RoleMatrixFixture,
    cc: LoanKind,
    mortgage: LoanKind,
    card: AccountAccess,
    card_d: AccountAccess,
    debit: AccountAccess,
    payer: AccountAccess,
    loans: Arc<InMemoryLoanRepo>,
    spy: Arc<SpyPublisher>,
    app: Router,
}

impl World {
    fn new() -> Self {
        let fx = RoleMatrixFixture::new();
        let cc = seed_system_kind("credit_card", "Credit Card", 3).unwrap_or_else(fail);
        let mortgage = seed_system_kind("mortgage", "Mortgage", 1).unwrap_or_else(fail);
        let card = account(AccountKind::CreditCard, fx.owner.member_id);
        let card_d = account(AccountKind::CreditCard, fx.owner.member_id);
        let debit = account(AccountKind::DebitCard, fx.owner.member_id);
        let payer = account(AccountKind::BankAccount, fx.member.member_id);
        let loans = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
            Vec::new(),
            [&card, &card_d, &debit, &payer]
                .into_iter()
                .map(|a| (fx.family_id, a.clone()))
                .collect(),
        ));
        let spy = Arc::new(SpyPublisher::new());
        let app = test_app_with_loans(
            Arc::new(InMemoryLoanKindRepo::with_kinds(vec![
                cc.clone(),
                mortgage.clone(),
            ])),
            Arc::clone(&loans),
            Arc::new(InMemoryMembershipReader::with_home_currency(&fx, "EUR").unwrap_or_else(fail)),
            Arc::clone(&spy),
        );
        Self {
            fx,
            cc,
            mortgage,
            card,
            card_d,
            debit,
            payer,
            loans,
            spy,
            app,
        }
    }

    async fn set_card(&self, card: &AccountAccess, amount: Decimal) {
        self.loans
            .set_card_balance(
                self.fx.family_id,
                card.account_id,
                SignedMoney::new(amount, eur()),
            )
            .await;
    }

    async fn post(&self, path: &str, body: &Value) -> (StatusCode, Value) {
        let req = post_req(
            path,
            self.fx.owner.user_id,
            &self.fx.family_header(),
            &body.to_string(),
        )
        .unwrap_or_else(fail);
        let (status, _, json) = send_json(self.app.clone(), req).await.unwrap_or_else(fail);
        (status, json)
    }

    async fn get(&self, path: &str) -> Value {
        let req =
            get_req(path, self.fx.owner.user_id, &self.fx.family_header()).unwrap_or_else(fail);
        let (status, _, json) = send_json(self.app.clone(), req).await.unwrap_or_else(fail);
        assert_eq!(status, StatusCode::OK, "{json}");
        json
    }

    async fn problem(
        &self,
        method: &str,
        path: &str,
        body: &Value,
        status: StatusCode,
        code: &str,
    ) {
        let fid = self.fx.family_header();
        let uid = self.fx.owner.user_id;
        let raw = body.to_string();
        let req = match method {
            "PUT" => put_req(path, uid, &fid, &raw),
            _ => post_req(path, uid, &fid, &raw),
        }
        .unwrap_or_else(fail);
        assert_problem(self.app.clone(), req, status, code)
            .await
            .unwrap_or_else(fail);
    }

    /// Registers a manual (unlinked) loan of `kind` and returns its id.
    async fn manual_loan(&self, kind: LoanKindId) -> String {
        let (status, json) = self
            .post("/loans", &loan_body(kind, Some("800.00"), None))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        id_of(&json)
    }

    /// Registers a loan linked to `card` in one step (`LN-57`) and returns its id.
    async fn linked_loan(&self, card: &AccountAccess) -> String {
        let (status, json) = self
            .post(
                "/loans",
                &loan_body(self.cc.id(), None, Some(card.account_id)),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        id_of(&json)
    }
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

#[tokio::test]
async fn ln_22_post_link_links_a_credit_card_loan_and_rejects_invalid_targets() {
    let w = World::new();
    w.set_card(&w.card, dec!(-1234.56)).await;
    let loan = w.manual_loan(w.cc.id()).await;
    let link = |card: &AccountAccess| json!({ "account_id": card.account_id.to_string() });

    // Callers without `ManageLoans` are refused by the route policy.
    for denied in [w.fx.child.user_id, w.fx.guest_view_loans.user_id] {
        let req = post_req(
            &format!("/loans/{loan}/link"),
            denied,
            &w.fx.family_header(),
            &link(&w.card).to_string(),
        )
        .unwrap();
        assert_problem(
            w.app.clone(),
            req,
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await
        .unwrap();
    }
    // (b) not a credit card; (d) a mortgage loan; unknown body field.
    let path = format!("/loans/{loan}/link");
    w.problem(
        "POST",
        &path,
        &link(&w.debit),
        StatusCode::UNPROCESSABLE_ENTITY,
        "ACCOUNT_NOT_CREDIT_CARD",
    )
    .await;
    let mortgage_loan = w.manual_loan(w.mortgage.id()).await;
    w.problem(
        "POST",
        &format!("/loans/{mortgage_loan}/link"),
        &link(&w.card),
        StatusCode::UNPROCESSABLE_ENTITY,
        "LOAN_KIND_NOT_LINKABLE",
    )
    .await;
    let mut extra = link(&w.card);
    extra["note"] = json!("x");
    w.problem(
        "POST",
        &path,
        &extra,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await;

    // Defaults: linked, derived balance, no event.
    let events_before = w.spy.events().await.len();
    let (status, json) = w.post(&path, &link(&w.card)).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["linked_account_id"], w.card.account_id.to_string());
    assert_eq!(json["balance_source"], "linked_account");
    assert_eq!(json["current_balance"]["amount"], "1234.56");
    assert_eq!(w.spy.events().await.len(), events_before);

    // (g) already linked.
    w.problem(
        "POST",
        &path,
        &link(&w.card_d),
        StatusCode::CONFLICT,
        "LOAN_ALREADY_LINKED",
    )
    .await;
}

#[tokio::test]
async fn ln_23_a_card_links_to_one_non_deleted_loan_only() {
    let w = World::new();
    let l1 = w.manual_loan(w.cc.id()).await;
    let l2 = w.manual_loan(w.cc.id()).await;
    let link = |card: &AccountAccess| json!({ "account_id": card.account_id.to_string() });

    let (status, _) = w.post(&format!("/loans/{l1}/link"), &link(&w.card)).await;
    assert_eq!(status, StatusCode::OK);
    w.problem(
        "POST",
        &format!("/loans/{l2}/link"),
        &link(&w.card),
        StatusCode::CONFLICT,
        "ACCOUNT_ALREADY_LINKED",
    )
    .await;

    // A soft-deleted loan still linked to `D` does not block a new link to `D`.
    let l0 = w.linked_loan(&w.card_d).await;
    let req = delete_req(
        &format!("/loans/{l0}"),
        w.fx.owner.user_id,
        &w.fx.family_header(),
    )
    .unwrap();
    assert_eq!(
        send(w.app.clone(), req).await.unwrap().status,
        StatusCode::NO_CONTENT
    );
    let (status, json) = w.post(&format!("/loans/{l2}/link"), &link(&w.card_d)).await;
    assert_eq!(status, StatusCode::OK, "{json}");
}

#[tokio::test]
async fn ln_24_put_on_a_linked_loan_locks_kind_and_balance_and_keeps_rejecting_link_field() {
    let w = World::new();
    let loan = w.linked_loan(&w.card).await;
    let path = format!("/loans/{loan}");

    w.problem(
        "PUT",
        &path,
        &update_body(w.mortgage.id(), None),
        StatusCode::UNPROCESSABLE_ENTITY,
        "LINKED_LOAN_KIND_LOCKED",
    )
    .await;
    w.problem(
        "PUT",
        &path,
        &update_body(w.cc.id(), Some("500.00")),
        StatusCode::UNPROCESSABLE_ENTITY,
        "LINKED_LOAN_BALANCE_DERIVED",
    )
    .await;
    let mut with_link = update_body(w.cc.id(), None);
    with_link["linked_account_id"] = json!(w.card.account_id.to_string());
    w.problem(
        "PUT",
        &path,
        &with_link,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await;

    // (c) other edits succeed and the balance stays derived.
    w.set_card(&w.card, dec!(-42.00)).await;
    let req = put_req(
        &path,
        w.fx.owner.user_id,
        &w.fx.family_header(),
        &update_body(w.cc.id(), None).to_string(),
    )
    .unwrap();
    let (status, _, json) = send_json(w.app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["name"], "Gold Card");
    assert_eq!(json["current_balance"]["amount"], "42.00");
    assert_eq!(json["balance_source"], "linked_account");

    // An unlinked loan never takes `current_balance` on PUT.
    let manual = w.manual_loan(w.cc.id()).await;
    w.problem(
        "PUT",
        &format!("/loans/{manual}"),
        &update_body(w.cc.id(), Some("500.00")),
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await;
}

#[tokio::test]
async fn ln_25_reads_and_plans_use_the_derived_card_balance() {
    let w = World::new();
    let loan = w.linked_loan(&w.card).await;
    let item = format!("/loans/{loan}");

    for (card_balance, expected) in [
        (dec!(-1234.56), "1234.56"),
        (dec!(0.00), "0.00"),
        (dec!(50.00), "0.00"),
    ] {
        w.set_card(&w.card, card_balance).await;
        let detail = w.get(&item).await;
        assert_eq!(detail["current_balance"]["amount"], expected);
        assert_eq!(detail["status"], "active");
        let list = w.get("/loans").await;
        let row = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["id"] == loan.as_str())
            .unwrap();
        assert_eq!(row["current_balance"]["amount"], expected);
    }

    // (d) the card is soft-deleted afterwards: its ledger history still counts.
    w.set_card(&w.card, dec!(-1234.56)).await;
    w.loans
        .soft_delete_account(w.fx.family_id, w.card.account_id)
        .await;
    assert_eq!(w.get(&item).await["current_balance"]["amount"], "1234.56");

    // Plans read the derived balance.
    let (status, plan) = w
        .post(
            "/loans/repayment-plan/generate",
            &json!({
                "strategy": "avalanche",
                "extra_budget": { "amount": "0.00", "currency": "EUR" }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let first = plan["projections"][0]["loans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["loan_id"] == loan.as_str())
        .unwrap();
    assert_eq!(first["starting_balance"]["amount"], "1234.56");
}

#[tokio::test]
async fn ln_25_plan_leaves_out_a_linked_loan_whose_card_has_no_debt() {
    let w = World::new();
    let linked = w.linked_loan(&w.card).await;
    let manual = w.manual_loan(w.mortgage.id()).await;
    w.set_card(&w.card, dec!(0.00)).await;

    let (status, plan) = w
        .post(
            "/loans/repayment-plan/generate",
            &json!({
                "strategy": "avalanche",
                "extra_budget": { "amount": "0.00", "currency": "EUR" }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    let ids: Vec<&str> = plan["loan_summaries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["loan_id"].as_str())
        .collect();
    assert_eq!(
        ids,
        [manual.as_str()],
        "zero-debt linked loan {linked} left out"
    );
    assert!(plan["excluded_loans"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn ln_26_payment_on_a_linked_loan_goes_into_the_card_principal_only() {
    let w = World::new();
    w.set_card(&w.card, dec!(-300.00)).await;
    let loan = w.linked_loan(&w.card).await;
    let path = format!("/loans/{loan}/payments");

    // Suggested next payment carries no interest.
    let detail = w.get(&format!("/loans/{loan}")).await;
    assert_eq!(
        detail["suggested_next_payment"]["interest_portion"]["amount"],
        "0.00"
    );

    w.problem(
        "POST",
        &path,
        &pay_body(&w.payer, "100.00", "90.00", "10.00"),
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_PAYMENT_SPLIT",
    )
    .await;
    w.problem(
        "POST",
        &path,
        &pay_body(&w.card, "100.00", "100.00", "0.00"),
        StatusCode::UNPROCESSABLE_ENTITY,
        "PAYER_IS_LINKED_ACCOUNT",
    )
    .await;

    let events_before = w.spy.events().await.len();
    let (status, json) = w
        .post(&path, &pay_body(&w.payer, "100.00", "100.00", "0.00"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
    assert_eq!(
        json["destination_account_id"],
        w.card.account_id.to_string()
    );
    assert_eq!(json["remaining_balance"]["amount"], "200.00");
    let events = w.spy.events().await;
    assert_eq!(events.len(), events_before + 1);
    assert!(matches!(
        events.last(),
        Some(DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
            source_account_id,
            destination_account_id: Some(dest),
            ..
        })) if *source_account_id == w.payer.account_id && *dest == w.card.account_id
    ));

    // (b) more than the derived balance: accepted, floors at zero, still active.
    let (status, json) = w
        .post(&path, &pay_body(&w.payer, "500.00", "500.00", "0.00"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
    assert_eq!(json["remaining_balance"]["amount"], "0.00");
    assert_eq!(w.get(&format!("/loans/{loan}")).await["status"], "active");

    // (e) card soft-deleted (`ACCOUNT_DELETED` keeps its API-wide `410`).
    w.loans
        .soft_delete_account(w.fx.family_id, w.card.account_id)
        .await;
    w.problem(
        "POST",
        &path,
        &pay_body(&w.payer, "10.00", "10.00", "0.00"),
        StatusCode::GONE,
        "ACCOUNT_DELETED",
    )
    .await;
}

#[tokio::test]
async fn ln_27_unlink_freezes_the_balance_and_blocks_reversing_linked_payments() {
    let w = World::new();
    w.set_card(&w.card, dec!(-700.00)).await;
    let loan = w.linked_loan(&w.card).await;
    let (status, payment) = w
        .post(
            &format!("/loans/{loan}/payments"),
            &pay_body(&w.payer, "60.00", "60.00", "0.00"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{payment}");
    // The ledger row has landed: the card now shows the lower debt.
    w.set_card(&w.card, dec!(-640.00)).await;

    let (status, json) = w.post(&format!("/loans/{loan}/unlink"), &Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["linked_account_id"], Value::Null);
    assert_eq!(json["balance_source"], "manual");
    assert_eq!(json["current_balance"]["amount"], "640.00");

    // Later card spending does not change the frozen balance.
    w.set_card(&w.card, dec!(-900.00)).await;
    assert_eq!(
        w.get(&format!("/loans/{loan}")).await["current_balance"]["amount"],
        "640.00"
    );

    let payment_id = payment["id"].as_str().unwrap();
    w.problem(
        "POST",
        &format!("/loans/{loan}/payments/{payment_id}/reverse"),
        &Value::Null,
        StatusCode::CONFLICT,
        "LINKED_PAYMENT_NOT_REVERSIBLE",
    )
    .await;
    w.problem(
        "POST",
        &format!("/loans/{loan}/unlink"),
        &Value::Null,
        StatusCode::CONFLICT,
        "LOAN_NOT_LINKED",
    )
    .await;
}

#[tokio::test]
async fn ln_57_post_loans_with_linked_account_id_registers_and_links_in_one_step() {
    let w = World::new();

    // (b) a balance input; (d) a debit card and a non-credit-card kind; nothing stored.
    let with_balance = loan_body(w.cc.id(), Some("300.00"), Some(w.card.account_id));
    w.problem(
        "POST",
        "/loans",
        &with_balance,
        StatusCode::UNPROCESSABLE_ENTITY,
        "LINKED_LOAN_BALANCE_DERIVED",
    )
    .await;
    w.problem(
        "POST",
        "/loans",
        &loan_body(w.cc.id(), None, Some(w.debit.account_id)),
        StatusCode::UNPROCESSABLE_ENTITY,
        "ACCOUNT_NOT_CREDIT_CARD",
    )
    .await;
    w.problem(
        "POST",
        "/loans",
        &loan_body(w.mortgage.id(), None, Some(w.card.account_id)),
        StatusCode::UNPROCESSABLE_ENTITY,
        "LOAN_KIND_NOT_LINKABLE",
    )
    .await;
    assert!(w.loans.loans_snapshot().await.is_empty());
    assert!(w.spy.events().await.is_empty());

    // (a) registered and linked; derived balance 0.00; only `LoanRegistered`.
    let (status, json) = w
        .post(
            "/loans",
            &loan_body(w.cc.id(), None, Some(w.card.account_id)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{json}");
    assert_eq!(json["linked_account_id"], w.card.account_id.to_string());
    assert_eq!(json["balance_source"], "linked_account");
    assert_eq!(json["current_balance"]["amount"], "0.00");
    assert_eq!(json["status"], "active");
    let events = w.spy.events().await;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events[0],
        DomainEvent::Debt(DebtEvent::LoanRegistered { .. })
    ));

    // (c) the card is already linked.
    w.problem(
        "POST",
        "/loans",
        &loan_body(w.cc.id(), None, Some(w.card.account_id)),
        StatusCode::CONFLICT,
        "ACCOUNT_ALREADY_LINKED",
    )
    .await;
    assert_eq!(w.loans.loans_snapshot().await.len(), 1);

    // (e) PUT keeps rejecting `linked_account_id`.
    let id = json["id"].as_str().unwrap();
    let mut put = update_body(w.cc.id(), None);
    put["linked_account_id"] = json!(w.card.account_id.to_string());
    w.problem(
        "PUT",
        &format!("/loans/{id}"),
        &put,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await;
}

fn eur() -> CurrencyCode {
    CurrencyCode::try_new("EUR").unwrap_or_else(fail)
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

fn loan_body(kind: LoanKindId, balance: Option<&str>, card: Option<AccountId>) -> Value {
    let mut body = json!({
        "name": "Visa",
        "loan_kind_id": kind.to_string(),
        "principal": { "amount": "5000.00", "currency": "EUR" },
        "annual_interest_rate_percent": "24.00",
        "monthly_payment": { "amount": "100.00", "currency": "EUR" },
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

fn update_body(kind: LoanKindId, balance: Option<&str>) -> Value {
    let mut body = json!({
        "name": "Gold Card",
        "loan_kind_id": kind.to_string(),
        "annual_interest_rate_percent": "29.90",
        "monthly_payment": { "amount": "150.00", "currency": "EUR" },
        "next_payment_date": "2026-12-15",
        "status": "active"
    });
    if let Some(amount) = balance {
        body["current_balance"] = json!({ "amount": amount, "currency": "EUR" });
    }
    body
}

fn pay_body(payer: &AccountAccess, amount: &str, principal: &str, interest: &str) -> Value {
    json!({
        "amount": { "amount": amount, "currency": "EUR" },
        "principal_portion": { "amount": principal, "currency": "EUR" },
        "interest_portion": { "amount": interest, "currency": "EUR" },
        "paid_date": Utc::now().date_naive().to_string(),
        "source_account_id": payer.account_id.to_string(),
        "purpose": "extra",
        "idempotency_key": Uuid::new_v4().to_string(),
    })
}
