//! Layer 2b Axum `oneshot()` integration tests for `/loans/{id}/payments` (`LN-47`, `LN-50`).

mod common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    InMemoryLoanKindRepo, InMemoryLoanRepo, InMemoryMembershipReader, RoleMatrixFixture,
    assert_problem, assert_security_headers, delete_req, get_req, post_req, seed_system_kind, send,
    send_json, test_app_with_loans,
};
use domain::{
    accounts::AccountKind,
    debt::{AnnualInterestRate, DebtEvent, LenderName, Loan, LoanName, LoanParams, LoanStatus},
    events::DomainEvent,
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, LoanId, LoanKindId, LoanPaymentId, MemberId,
        NonNegativeMoney, PositiveMoney,
    },
};
use infrastructure::{db::pagination::PageCursor, events::SpyPublisher};

#[tokio::test]
async fn ln_47_post_loan_payment_idempotency_replay_returns_200_and_conflicts_return_409() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let l1 = sample_loan(
        fx.family_id,
        sys.id(),
        "L1",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let l2 = sample_loan(
        fx.family_id,
        sys.id(),
        "L2",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let acct = eur_account(fx.member.member_id, false);
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![
            (l1.clone(), sys.name().clone()),
            (l2.clone(), sys.name().clone()),
        ],
        vec![(fx.family_id, acct.clone())],
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, sys.clone(), Arc::clone(&repo), Arc::clone(&spy));
    let fid = fx.family_header();
    let key = Uuid::new_v4();
    let body = payment_body(
        acct.account_id,
        "250.00",
        "240.00",
        "10.00",
        "2026-12-10",
        key,
    );

    // Initial commit -> 201 Created, 1 event.
    let (status1, _, p1) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", l1.id()),
            fx.member.user_id,
            &fid,
            &body.to_string(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(status1, StatusCode::CREATED);
    assert_eq!(spy.events().await.len(), 1);

    // (a) Identical replay by M1 -> 200 OK, 0 new events.
    let (status2, _, p2) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", l1.id()),
            fx.member.user_id,
            &fid,
            &body.to_string(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(p1["id"], p2["id"]);
    assert_eq!(spy.events().await.len(), 1);

    // (b) Different amount on L1 -> 409 IDEMPOTENCY_CONFLICT.
    let diff_amt = payment_body(
        acct.account_id,
        "260.00",
        "250.00",
        "10.00",
        "2026-12-10",
        key,
    );
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", l1.id()),
            fx.member.user_id,
            &fid,
            &diff_amt.to_string(),
        )
        .unwrap(),
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await
    .unwrap();

    // (c) Identical body by M2 (Owner) -> 409 IDEMPOTENCY_CONFLICT.
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", l1.id()),
            fx.owner.user_id,
            &fid,
            &body.to_string(),
        )
        .unwrap(),
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await
    .unwrap();

    // (e) Identical body with a different purpose -> 409 IDEMPOTENCY_CONFLICT.
    let mut diff_purpose = body.clone();
    diff_purpose["purpose"] = json!("extra");
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", l1.id()),
            fx.member.user_id,
            &fid,
            &diff_purpose.to_string(),
        )
        .unwrap(),
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await
    .unwrap();
    assert_eq!(p1["purpose"], "installment");

    // (d) Same key K against L2 -> 409 IDEMPOTENCY_CONFLICT.
    assert_problem(
        app,
        post_req(
            &format!("/loans/{}/payments", l2.id()),
            fx.member.user_id,
            &fid,
            &body.to_string(),
        )
        .unwrap(),
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await
    .unwrap();

    let snapshot = repo.loans_snapshot().await;
    assert_eq!(snapshot[0].current_balance().amount(), dec!(760.00));
    assert_eq!(snapshot[1].current_balance().amount(), dec!(1000.00));
    assert_eq!(spy.events().await.len(), 1);
}

#[tokio::test]
async fn ln_50_post_loan_payment_rejects_paid_date_outside_window_with_422() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Dated",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let acct = eur_account(fx.member.member_id, false);
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(loan.clone(), sys.name().clone())],
        vec![(fx.family_id, acct.clone())],
    ));
    let app = app_with(&fx, sys, repo, Arc::new(SpyPublisher::new()));
    let fid = fx.family_header();
    let uri = format!("/loans/{}/payments", loan.id());
    let post = |paid_date: &str| {
        let body = payment_body(
            acct.account_id,
            "110.00",
            "100.00",
            "10.00",
            paid_date,
            Uuid::new_v4(),
        );
        post_req(&uri, fx.member.user_id, &fid, &body.to_string()).unwrap()
    };

    // Before opened_date (2026-11-01) and after tomorrow -> 422 INVALID_PAYMENT_DATE.
    for bad in ["2026-10-31", "2099-01-01"] {
        assert_problem(
            app.clone(),
            post(bad),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_PAYMENT_DATE",
        )
        .await
        .unwrap();
    }
    // A payment on 2026-12-05 moves the lower bound: 2026-12-04 is now rejected.
    let (status, _, json) = send_json(app.clone(), post("2026-12-05")).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(json["purpose"], "installment");
    assert_problem(
        app,
        post("2026-12-04"),
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_PAYMENT_DATE",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn post_loan_payment_enforces_full_rbac_matrix_including_guest_helpers() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Mother Loan",
        dec!(5000.00),
        LoanStatus::Active,
        None,
    );
    let member_acct = eur_account(fx.member.member_id, false);
    let guest_own_acct = eur_account(fx.guest_view_loans_record_own.member_id, false);
    let child_acct = eur_account(fx.child.member_id, false);
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(loan.clone(), sys.name().clone())],
        vec![
            (fx.family_id, member_acct.clone()),
            (fx.family_id, guest_own_acct.clone()),
            (fx.family_id, child_acct.clone()),
        ],
    ));
    let app = app_with(&fx, sys, repo, Arc::new(SpyPublisher::new()));
    let fid = fx.family_header();
    let uri = format!("/loans/{}/payments", loan.id());

    // Allowed: Owner, Member, Guest([ViewLoans, RecordAnyTransaction]) paying from Member's account,
    // and Guest([ViewLoans, RecordOwnTransactions]) paying from own account.
    for (actor, acct_id) in [
        (&fx.owner, member_acct.account_id),
        (&fx.member, member_acct.account_id),
        (&fx.guest_view_loans_record_any, member_acct.account_id),
        (&fx.guest_view_loans_record_own, guest_own_acct.account_id),
        (&fx.guest_all, member_acct.account_id),
    ] {
        let body = payment_body(
            acct_id,
            "110.00",
            "100.00",
            "10.00",
            "2026-12-10",
            Uuid::new_v4(),
        );
        let (status, headers, _) = send_json(
            app.clone(),
            post_req(&uri, actor.user_id, &fid, &body.to_string()).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_security_headers(&headers).unwrap();
    }

    // Forbidden: Guest([ViewLoans, RecordOwnTransactions]) on Member's account,
    // Guest([ViewLoans]), Guest([RecordAnyTransaction]), Guest([]), Child even on own account.
    for (actor, acct_id) in [
        (&fx.guest_view_loans_record_own, member_acct.account_id),
        (&fx.guest_view_loans, member_acct.account_id),
        (&fx.guest_record_any, member_acct.account_id),
        (&fx.guest_none, member_acct.account_id),
        (&fx.child, child_acct.account_id),
    ] {
        let body = payment_body(
            acct_id,
            "110.00",
            "100.00",
            "10.00",
            "2026-12-10",
            Uuid::new_v4(),
        );
        assert_problem(
            app.clone(),
            post_req(&uri, actor.user_id, &fid, &body.to_string()).unwrap(),
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn post_loan_payment_records_partial_and_payoff_and_emits_expected_events() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Car Loan",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let acct = eur_account(fx.member.member_id, false);
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(loan.clone(), sys.name().clone())],
        vec![(fx.family_id, acct.clone())],
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, sys, repo, Arc::clone(&spy));
    let fid = fx.family_header();
    let uri = format!("/loans/{}/payments", loan.id());

    let p1_body = payment_body(
        acct.account_id,
        "250.00",
        "240.00",
        "10.00",
        "2026-12-05",
        Uuid::new_v4(),
    );
    let (s1, _, j1) = send_json(
        app.clone(),
        post_req(&uri, fx.member.user_id, &fid, &p1_body.to_string()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(s1, StatusCode::CREATED);
    assert_eq!(j1["ledger_status"], "pending");
    assert!(j1["linked_transaction_id"].is_null());
    assert_eq!(j1["remaining_balance"]["amount"], "760.00");

    let p2_body = payment_body(
        acct.account_id,
        "770.00",
        "760.00",
        "10.00",
        "2026-12-08",
        Uuid::new_v4(),
    );
    let (s2, _, j2) = send_json(
        app,
        post_req(&uri, fx.member.user_id, &fid, &p2_body.to_string()).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(s2, StatusCode::CREATED);
    assert_eq!(j2["remaining_balance"]["amount"], "0.00");

    let events = spy.events().await;
    assert_eq!(events.len(), 3);
    assert!(matches!(
        &events[0],
        DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { loan_name, destination_account_id: None, .. })
            if loan_name.as_str() == "Car Loan"
    ));
    assert!(matches!(
        &events[1],
        DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { .. })
    ));
    assert!(
        matches!(&events[2], DomainEvent::Debt(DebtEvent::LoanPaidOff { loan_id, .. }) if *loan_id == loan.id())
    );
}

#[tokio::test]
async fn get_loan_payments_paginates_keyset_and_rejects_invalid_or_non_v7_cursors() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Keyset",
        dec!(2000.00),
        LoanStatus::Active,
        None,
    );
    let deleted = sample_loan(
        fx.family_id,
        sys.id(),
        "Deleted",
        dec!(500.00),
        LoanStatus::Paused,
        Some(DateTime::UNIX_EPOCH),
    );
    let acct = eur_account(fx.member.member_id, false);
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![
            (loan.clone(), sys.name().clone()),
            (deleted.clone(), sys.name().clone()),
        ],
        vec![(fx.family_id, acct.clone())],
    ));
    let app = app_with(&fx, sys, repo, Arc::new(SpyPublisher::new()));
    let fid = fx.family_header();
    for day in ["2026-12-01", "2026-12-02", "2026-12-03"] {
        let b = payment_body(
            acct.account_id,
            "110.00",
            "100.00",
            "10.00",
            day,
            Uuid::new_v4(),
        );
        let (st, _, _) = send_json(
            app.clone(),
            post_req(
                &format!("/loans/{}/payments", loan.id()),
                fx.member.user_id,
                &fid,
                &b.to_string(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(st, StatusCode::CREATED);
    }

    let (st1, _, page1) = send_json(
        app.clone(),
        get_req(
            &format!("/loans/{}/payments?limit=2", loan.id()),
            fx.guest_view_loans.user_id,
            &fid,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(page1["items"].as_array().map(Vec::len), Some(2));
    assert_eq!(page1["has_more"], true);
    let cursor = page1["next_cursor"].as_str().unwrap();

    let (st2, _, page2) = send_json(
        app.clone(),
        get_req(
            &format!("/loans/{}/payments?limit=2&cursor={cursor}", loan.id()),
            fx.guest_view_loans.user_id,
            &fid,
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(page2["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(page2["has_more"], false);

    // Invalid cursors (garbage, v4 UUID, non-midnight timestamp) and limits.
    let v4_cursor = PageCursor::new(
        NaiveDate::from_ymd_opt(2026, 12, 2)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc(),
        Uuid::new_v4(),
    )
    .encode();
    let non_midnight_cursor = PageCursor::new(
        NaiveDate::from_ymd_opt(2026, 12, 2)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_utc(),
        LoanPaymentId::now_v7().into_inner(),
    )
    .encode();
    for bad in ["not-b64!!".to_owned(), v4_cursor, non_midnight_cursor] {
        assert_problem(
            app.clone(),
            get_req(
                &format!("/loans/{}/payments?cursor={bad}", loan.id()),
                fx.guest_view_loans.user_id,
                &fid,
            )
            .unwrap(),
            StatusCode::BAD_REQUEST,
            "INVALID_CURSOR",
        )
        .await
        .unwrap();
    }
    for bad_lim in ["0", "51", "abc"] {
        assert_problem(
            app.clone(),
            get_req(
                &format!("/loans/{}/payments?limit={bad_lim}", loan.id()),
                fx.guest_view_loans.user_id,
                &fid,
            )
            .unwrap(),
            StatusCode::BAD_REQUEST,
            "INVALID_PAGE_LIMIT",
        )
        .await
        .unwrap();
    }

    assert_problem(
        app.clone(),
        get_req(
            &format!("/loans/{}/payments", deleted.id()),
            fx.guest_view_loans.user_id,
            &fid,
        )
        .unwrap(),
        StatusCode::GONE,
        "LOAN_DELETED",
    )
    .await
    .unwrap();

    assert_problem(
        app.clone(),
        get_req(
            &format!("/loans/{}/payments", LoanId::new_v4()),
            fx.guest_view_loans.user_id,
            &fid,
        )
        .unwrap(),
        StatusCode::NOT_FOUND,
        "LOAN_NOT_FOUND",
    )
    .await
    .unwrap();

    assert_problem(
        app,
        get_req(
            &format!("/loans/{}/payments", loan.id()),
            fx.child.user_id,
            &fid,
        )
        .unwrap(),
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn post_loan_payment_maps_400_404_409_410_422_and_500_sanitized() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let active = sample_loan(
        fx.family_id,
        sys.id(),
        "Active",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let paused = sample_loan(
        fx.family_id,
        sys.id(),
        "Paused",
        dec!(1000.00),
        LoanStatus::Paused,
        None,
    );
    let deleted_loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Del",
        dec!(1000.00),
        LoanStatus::Active,
        Some(DateTime::UNIX_EPOCH),
    );
    let active_acct = eur_account(fx.member.member_id, false);
    let deleted_acct = eur_account(fx.member.member_id, true);
    let mdl_acct = AccountAccess {
        currency: CurrencyCode::try_new("MDL").unwrap(),
        ..eur_account(fx.member.member_id, false)
    };
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![
            (active.clone(), sys.name().clone()),
            (paused.clone(), sys.name().clone()),
            (deleted_loan.clone(), sys.name().clone()),
        ],
        vec![
            (fx.family_id, active_acct.clone()),
            (fx.family_id, deleted_acct.clone()),
            (fx.family_id, mdl_acct.clone()),
        ],
    ));
    let app = app_with(&fx, sys.clone(), repo, Arc::new(SpyPublisher::new()));
    let fid = fx.family_header();
    let uid = fx.owner.user_id;

    // 400 INVALID_LOAN_ID on non-UUID or v7 loan_id.
    for bad_id in ["bad-id".to_owned(), Uuid::now_v7().to_string()] {
        let body = payment_body(
            active_acct.account_id,
            "100.00",
            "90.00",
            "10.00",
            "2026-12-10",
            Uuid::new_v4(),
        );
        assert_problem(
            app.clone(),
            post_req(
                &format!("/loans/{bad_id}/payments"),
                uid,
                &fid,
                &body.to_string(),
            )
            .unwrap(),
            StatusCode::BAD_REQUEST,
            "INVALID_LOAN_ID",
        )
        .await
        .unwrap();
    }

    // 400 INVALID_JSON on v7 source_account_id and unknown field.
    let mut bad_acct_ver = payment_body(
        active_acct.account_id,
        "100.00",
        "90.00",
        "10.00",
        "2026-12-10",
        Uuid::new_v4(),
    );
    bad_acct_ver["source_account_id"] = json!(Uuid::now_v7().to_string());
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", active.id()),
            uid,
            &fid,
            &bad_acct_ver.to_string(),
        )
        .unwrap(),
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await
    .unwrap();

    let mut extra_field = payment_body(
        active_acct.account_id,
        "100.00",
        "90.00",
        "10.00",
        "2026-12-10",
        Uuid::new_v4(),
    );
    extra_field["unexpected"] = json!(true);
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", active.id()),
            uid,
            &fid,
            &extra_field.to_string(),
        )
        .unwrap(),
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await
    .unwrap();

    let cases = vec![
        (
            LoanId::new_v4(),
            active_acct.account_id,
            "100.00",
            "90.00",
            "10.00",
            StatusCode::NOT_FOUND,
            "LOAN_NOT_FOUND",
        ),
        (
            active.id(),
            AccountId::new_v4(),
            "100.00",
            "90.00",
            "10.00",
            StatusCode::NOT_FOUND,
            "ACCOUNT_NOT_FOUND",
        ),
        (
            deleted_loan.id(),
            active_acct.account_id,
            "100.00",
            "90.00",
            "10.00",
            StatusCode::GONE,
            "LOAN_DELETED",
        ),
        (
            active.id(),
            deleted_acct.account_id,
            "100.00",
            "90.00",
            "10.00",
            StatusCode::GONE,
            "ACCOUNT_DELETED",
        ),
        (
            paused.id(),
            active_acct.account_id,
            "100.00",
            "90.00",
            "10.00",
            StatusCode::CONFLICT,
            "LOAN_NOT_ACTIVE",
        ),
        (
            active.id(),
            mdl_acct.account_id,
            "100.00",
            "90.00",
            "10.00",
            StatusCode::UNPROCESSABLE_ENTITY,
            // A payer in another currency needs `source_amount` (`LN-55` (b), revised `LN-15`).
            "CROSS_CURRENCY_SOURCE_AMOUNT_REQUIRED",
        ),
        (
            active.id(),
            active_acct.account_id,
            "100.00",
            "80.00",
            "10.00",
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_PAYMENT_SPLIT",
        ),
        (
            active.id(),
            active_acct.account_id,
            "1010.00",
            "1000.01",
            "9.99",
            StatusCode::UNPROCESSABLE_ENTITY,
            "LOAN_OVERPAYMENT",
        ),
        (
            active.id(),
            active_acct.account_id,
            "0.00",
            "0.00",
            "0.00",
            StatusCode::UNPROCESSABLE_ENTITY,
            "NON_POSITIVE_AMOUNT",
        ),
        (
            active.id(),
            active_acct.account_id,
            "100.00",
            "-1.00",
            "101.00",
            StatusCode::UNPROCESSABLE_ENTITY,
            "NEGATIVE_AMOUNT",
        ),
    ];
    for (lid, aid, amt, prin, intr, status, code) in cases {
        let body = payment_body(aid, amt, prin, intr, "2026-12-10", Uuid::new_v4());
        assert_problem(
            app.clone(),
            post_req(
                &format!("/loans/{lid}/payments"),
                uid,
                &fid,
                &body.to_string(),
            )
            .unwrap(),
            status,
            code,
        )
        .await
        .unwrap();
    }

    // Sanitized 500 INTERNAL_ERROR when repository fails.
    let failing_app = test_app_with_loans(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![sys])),
        Arc::new(InMemoryLoanRepo::failing("postgres://secret-dsn-leaked")),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );
    let body = payment_body(
        active_acct.account_id,
        "100.00",
        "90.00",
        "10.00",
        "2026-12-10",
        Uuid::new_v4(),
    );
    let err_json = assert_problem(
        failing_app,
        post_req(
            &format!("/loans/{}/payments", active.id()),
            uid,
            &fid,
            &body.to_string(),
        )
        .unwrap(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
    )
    .await
    .unwrap();
    assert!(
        !err_json["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("secret-dsn-leaked")
    );
}

#[tokio::test]
async fn reverse_loan_payment_enforces_seven_actor_rbac_validation_and_reopens_paid_off_loan() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let fid = fx.family_header();
    let own_acct = eur_account(fx.guest_view_loans_record_own.member_id, false);
    let other_acct = eur_account(fx.member.member_id, false);
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Mortgage",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(loan.clone(), sys.name().clone())],
        vec![
            (fx.family_id, own_acct.clone()),
            (fx.family_id, other_acct.clone()),
        ],
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, sys.clone(), Arc::clone(&repo), Arc::clone(&spy));

    // Path validation: non-v4 loan_id & non-v7 payment_id -> 400.
    let v7 = LoanPaymentId::now_v7();
    let v4 = LoanId::new_v4();
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{v7}/payments/{v7}/reverse"),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
        StatusCode::BAD_REQUEST,
        "INVALID_LOAN_ID",
    )
    .await
    .unwrap();
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments/{v4}/reverse", loan.id()),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
        StatusCode::BAD_REQUEST,
        "INVALID_LOAN_PAYMENT_ID",
    )
    .await
    .unwrap();

    // Helper closure-style sequence: pay 1000 principal (pays off loan) from Guest own account -> reverse it.
    let (_, _, pay1) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", loan.id()),
            fx.guest_view_loans_record_own.user_id,
            &fid,
            &payment_body(
                own_acct.account_id,
                "1010.00",
                "1000.00",
                "10.00",
                "2026-12-05",
                Uuid::new_v4(),
            )
            .to_string(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let p1_id = pay1["id"].as_str().unwrap();

    // Denied actors on own_acct reversal: Child, Guest(none), Guest(ViewLoans), Guest(RecordAny only).
    for denied in [
        fx.child.user_id,
        fx.guest_none.user_id,
        fx.guest_view_loans.user_id,
        fx.guest_record_any.user_id,
    ] {
        assert_problem(
            app.clone(),
            post_req(
                &format!("/loans/{}/payments/{p1_id}/reverse", loan.id()),
                denied,
                &fid,
                "",
            )
            .unwrap(),
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await
        .unwrap();
    }

    // Record another setup on a second loan owned-payer test: Guest([ViewLoans, RecordOwnTransactions])
    // cannot reverse payment from someone else's account, whereas Guest([ViewLoans, RecordAnyTransaction]) & Member & Owner can.
    let (_, _, pay2_other) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments/{p1_id}/reverse", loan.id()),
            fx.guest_view_loans_record_own.user_id,
            &fid,
            "",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(pay2_other["reversed_at"].as_str().is_some());

    // Loan reopened to Active & balance restored to 1000.00.
    let (get_status, _, loan_after) = send_json(
        app.clone(),
        get_req(&format!("/loans/{}", loan.id()), fx.owner.user_id, &fid).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(get_status, StatusCode::OK);
    assert_eq!(loan_after["status"], "active");
    assert_eq!(loan_after["current_balance"]["amount"], "1000.00");

    // Reversing a payment on other_acct: Guest([ViewLoans, RecordOwn]) denied; Guest([ViewLoans, RecordAny]) & Member allowed.
    for allowed_uid in [
        fx.owner.user_id,
        fx.member.user_id,
        fx.guest_view_loans_record_any.user_id,
    ] {
        let (_, _, p) = send_json(
            app.clone(),
            post_req(
                &format!("/loans/{}/payments", loan.id()),
                fx.member.user_id,
                &fid,
                &payment_body(
                    other_acct.account_id,
                    "110.00",
                    "100.00",
                    "10.00",
                    "2026-12-05",
                    Uuid::new_v4(),
                )
                .to_string(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        let pid = p["id"].as_str().unwrap();

        assert_problem(
            app.clone(),
            post_req(
                &format!("/loans/{}/payments/{pid}/reverse", loan.id()),
                fx.guest_view_loans_record_own.user_id,
                &fid,
                "",
            )
            .unwrap(),
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await
        .unwrap();

        let (rev_status, rev_hdrs, rev_json) = send_json(
            app.clone(),
            post_req(
                &format!("/loans/{}/payments/{pid}/reverse", loan.id()),
                allowed_uid,
                &fid,
                "",
            )
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(rev_status, StatusCode::OK);
        assert_security_headers(&rev_hdrs).unwrap();
        assert!(rev_json["reversed_at"].as_str().is_some());
    }
    assert!(
        spy.events()
            .await
            .iter()
            .any(|e| matches!(e, DomainEvent::Debt(DebtEvent::LoanPaymentReversed { .. })))
    );
}

#[tokio::test]
async fn ln_29_http_reverse_payment_enforces_latest_only_already_reversed_and_deleted_guards() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let fid = fx.family_header();
    let acct = eur_account(fx.owner.member_id, false);
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "Auto",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(loan.clone(), sys.name().clone())],
        vec![(fx.family_id, acct.clone())],
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, sys.clone(), Arc::clone(&repo), Arc::clone(&spy));

    let (_, _, p1) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", loan.id()),
            fx.owner.user_id,
            &fid,
            &payment_body(
                acct.account_id,
                "250.00",
                "240.00",
                "10.00",
                "2026-12-05",
                Uuid::new_v4(),
            )
            .to_string(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let (_, _, p2) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments", loan.id()),
            fx.owner.user_id,
            &fid,
            &payment_body(
                acct.account_id,
                "250.00",
                "240.00",
                "10.00",
                "2026-12-08",
                Uuid::new_v4(),
            )
            .to_string(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let p1_id = p1["id"].as_str().unwrap();
    let p2_id = p2["id"].as_str().unwrap();

    // Non-latest -> 409 PAYMENT_NOT_LATEST.
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments/{p1_id}/reverse", loan.id()),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
        StatusCode::CONFLICT,
        "PAYMENT_NOT_LATEST",
    )
    .await
    .unwrap();

    // Latest -> 200 OK, then repeat -> 409 PAYMENT_ALREADY_REVERSED.
    let (ok_status, _, _) = send_json(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments/{p2_id}/reverse", loan.id()),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(ok_status, StatusCode::OK);
    assert_problem(
        app.clone(),
        post_req(
            &format!("/loans/{}/payments/{p2_id}/reverse", loan.id()),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
        StatusCode::CONFLICT,
        "PAYMENT_ALREADY_REVERSED",
    )
    .await
    .unwrap();

    // Missing payment -> 404 LOAN_PAYMENT_NOT_FOUND.
    assert_problem(
        app.clone(),
        post_req(
            &format!(
                "/loans/{}/payments/{}/reverse",
                loan.id(),
                LoanPaymentId::now_v7()
            ),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
        StatusCode::NOT_FOUND,
        "LOAN_PAYMENT_NOT_FOUND",
    )
    .await
    .unwrap();

    // Soft-deleted loan -> 410 LOAN_DELETED.
    let del_resp = send(
        app.clone(),
        delete_req(&format!("/loans/{}", loan.id()), fx.owner.user_id, &fid).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(del_resp.status, StatusCode::NO_CONTENT);
    assert_problem(
        app,
        post_req(
            &format!("/loans/{}/payments/{p1_id}/reverse", loan.id()),
            fx.owner.user_id,
            &fid,
            "",
        )
        .unwrap(),
        StatusCode::GONE,
        "LOAN_DELETED",
    )
    .await
    .unwrap();
}

/// `LN-56` (2b). The ledger half (the `Reversal` returns `4875.00 MDL` to `A`) is covered by
/// `ld_31_reversal_of_cross_currency_linked_loan_payment_mirrors_both_legs` in `domain`.
#[tokio::test]
async fn ln_56_cross_currency_payment_lists_replays_and_reverses_by_source_amount() {
    let fx = RoleMatrixFixture::new();
    let sys = seed_system_kind("mortgage", "Mortgage", 1).unwrap();
    let fid = fx.family_header();
    let mdl_acct = AccountAccess {
        currency: CurrencyCode::try_new("MDL").unwrap(),
        ..eur_account(fx.member.member_id, false)
    };
    let eur_acct = eur_account(fx.member.member_id, false);
    let loan = sample_loan(
        fx.family_id,
        sys.id(),
        "EUR mortgage",
        dec!(1000.00),
        LoanStatus::Active,
        None,
    );
    let repo = Arc::new(InMemoryLoanRepo::with_loans_and_accounts(
        vec![(loan.clone(), sys.name().clone())],
        vec![
            (fx.family_id, mdl_acct.clone()),
            (fx.family_id, eur_acct.clone()),
        ],
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = app_with(&fx, sys.clone(), Arc::clone(&repo), Arc::clone(&spy));
    let payments_uri = format!("/loans/{}/payments", loan.id());
    let post =
        |body: &Value| post_req(&payments_uri, fx.member.user_id, &fid, &body.to_string()).unwrap();
    let key = Uuid::new_v4();
    let with_source = |key: Uuid, account: AccountId, source: Option<&str>| {
        let mut body = payment_body(account, "250.00", "240.00", "10.00", "2026-12-10", key);
        if let Some(amount) = source {
            body["source_amount"] = json!({ "amount": amount, "currency": "MDL" });
        }
        body
    };
    let body = with_source(key, mdl_acct.account_id, Some("4875.00"));

    let (status, _, created) = send_json(app.clone(), post(&body)).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created["source_amount"],
        json!({ "amount": "4875.00", "currency": "MDL" })
    );
    assert!(matches!(
        spy.events().await.first(),
        Some(DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { source_amount: Some(source), .. }))
            if source.amount() == dec!(4875.00) && source.currency().as_str() == "MDL"
    ));

    // Listing shows the loan amount and the source amount.
    let (status, _, page) = send_json(
        app.clone(),
        get_req(&payments_uri, fx.member.user_id, &fid).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        page["items"][0]["amount"],
        json!({ "amount": "250.00", "currency": "EUR" })
    );
    assert_eq!(
        page["items"][0]["source_amount"],
        json!({ "amount": "4875.00", "currency": "MDL" })
    );

    // (a) Same body replays with 200; (b) a different source_amount conflicts.
    let (status, _, replayed) = send_json(app.clone(), post(&body)).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed["id"], created["id"]);
    assert_problem(
        app.clone(),
        post(&with_source(key, mdl_acct.account_id, Some("4900.00"))),
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await
    .unwrap();

    // LN-55 (b) and (d) over HTTP.
    assert_problem(
        app.clone(),
        post(&with_source(Uuid::new_v4(), mdl_acct.account_id, None)),
        StatusCode::UNPROCESSABLE_ENTITY,
        "CROSS_CURRENCY_SOURCE_AMOUNT_REQUIRED",
    )
    .await
    .unwrap();
    let mut eur_with_source = with_source(Uuid::new_v4(), eur_acct.account_id, None);
    eur_with_source["source_amount"] = json!({ "amount": "250.00", "currency": "EUR" });
    assert_problem(
        app.clone(),
        post(&eur_with_source),
        StatusCode::UNPROCESSABLE_ENTITY,
        "SAME_CURRENCY_SOURCE_AMOUNT_FORBIDDEN",
    )
    .await
    .unwrap();

    // Reversal follows LN-28: the balance returns by the principal, in EUR.
    let payment_id = created["id"].as_str().unwrap();
    let (status, _, reversed) = send_json(
        app.clone(),
        post_req(
            &format!("{payments_uri}/{payment_id}/reverse"),
            fx.member.user_id,
            &fid,
            "",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(reversed["reversed_at"].as_str().is_some());
    assert_eq!(
        reversed["source_amount"],
        json!({ "amount": "4875.00", "currency": "MDL" })
    );
    let (_, _, loan_after) = send_json(
        app.clone(),
        get_req(&format!("/loans/{}", loan.id()), fx.member.user_id, &fid).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        loan_after["current_balance"],
        json!({ "amount": "1000.00", "currency": "EUR" })
    );

    // A same-currency payment lists `source_amount: null`.
    let (status, _, same) = send_json(
        app.clone(),
        post(&with_source(Uuid::new_v4(), eur_acct.account_id, None)),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(same["source_amount"], Value::Null);
}

fn app_with(
    fx: &RoleMatrixFixture,
    sys: domain::debt::LoanKind,
    loans: Arc<InMemoryLoanRepo>,
    spy: Arc<SpyPublisher>,
) -> Router {
    test_app_with_loans(
        Arc::new(InMemoryLoanKindRepo::with_kinds(vec![sys])),
        loans,
        Arc::new(InMemoryMembershipReader::from_fixture(fx)),
        spy,
    )
}

fn eur_account(owner_member_id: MemberId, is_deleted: bool) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id,
        kind: AccountKind::BankAccount,
        currency: CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!()),
        is_deleted,
    }
}

fn sample_loan(
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
    name: &str,
    balance: rust_decimal::Decimal,
    status: LoanStatus,
    deleted_at: Option<DateTime<Utc>>,
) -> Loan {
    let eur = CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!());
    let d = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap_or(NaiveDate::MIN);
    // LN-50: opened before every `paid_date` used here (the HTTP handlers read the real clock).
    let opened_date = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap_or(NaiveDate::MIN);
    Loan::reconstitute(LoanParams {
        id: LoanId::new_v4(),
        family_id,
        name: LoanName::try_new(name).unwrap_or_else(|_| unreachable!()),
        lender: Some(LenderName::try_new("maib").unwrap_or_else(|_| unreachable!())),
        loan_kind_id,
        linked_account_id: None,
        principal: PositiveMoney::new(dec!(10000.00), eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        current_balance: NonNegativeMoney::new(balance, eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        annual_interest_rate: AnnualInterestRate::from_percent_str("12")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: PositiveMoney::new(dec!(250.00), eur).unwrap_or_else(|_| unreachable!()),
        next_payment_date: d,
        payment_due_day: 15,
        opened_date,
        expected_payoff_date: None,
        status,
        created_at: DateTime::UNIX_EPOCH,
        deleted_at,
    })
}

fn payment_body(
    source_account_id: AccountId,
    amount: &str,
    principal: &str,
    interest: &str,
    paid_date: &str,
    idempotency_key: Uuid,
) -> Value {
    json!({
        "amount": { "amount": amount, "currency": "EUR" },
        "principal_portion": { "amount": principal, "currency": "EUR" },
        "interest_portion": { "amount": interest, "currency": "EUR" },
        "paid_date": paid_date,
        "source_account_id": source_account_id.to_string(),
        "purpose": "installment",
        "idempotency_key": idempotency_key.to_string(),
    })
}
