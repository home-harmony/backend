//! Layer 2b Axum `oneshot()` integration tests for `ledger_service` (Slices B2, B3 & B4).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    FakeExchangeRateReader, InMemoryCategoryRepo, InMemoryMembershipReader,
    InMemoryTransactionRepo, RoleMatrixFixture, TestActor, assert_problem, assert_security_headers,
    delete_req, get_req, post_req, put_req, seed_account_access, seed_custom_category,
    seed_system_category, send, send_json, soft_delete_category_seed, test_app,
    test_app_with_rates,
};
use domain::{
    accounts::AccountKind,
    events::DomainEvent,
    ledger::{CategoryKind, LedgerEvent, Transaction, TransactionKind, TransactionParams},
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, MemberId, PositiveMoney,
        SignedMoney, TransactionId,
    },
};
use infrastructure::{db::pagination::PageCursor, events::SpyPublisher};

// ─── Categories: RBAC Matrix, Filtering & CRUD ───────────────────────────────

#[tokio::test]
async fn get_categories_role_matrix_all_seven_actors() {
    let fx = RoleMatrixFixture::new();
    let sys_inc = seed_system_category("Salary", CategoryKind::Income).unwrap();
    let custom_exp =
        seed_custom_category(fx.family_id, &fx.owner, "Pets", CategoryKind::Expense).unwrap();
    let other_exp = seed_custom_category(
        fx.other_family_id,
        &fx.owner,
        "OtherFam",
        CategoryKind::Expense,
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        sys_inc, custom_exp, other_exp,
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    let allowed: [&TestActor; 6] = [
        &fx.owner,
        &fx.member,
        &fx.child,
        &fx.guest_view,
        &fx.guest_record_own,
        &fx.guest_record_any,
    ];
    for actor in allowed {
        let req = get_req(
            "/categories",
            Some(actor.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers).unwrap();
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
    }

    let req = get_req(
        "/categories",
        Some(fx.guest_none.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
}

#[tokio::test]
async fn get_categories_filters_by_kind_and_include_deleted_and_rejects_bad_query() {
    let fx = RoleMatrixFixture::new();
    let sys_inc = seed_system_category("Salary", CategoryKind::Income).unwrap();
    let sys_trf = seed_system_category("Transfer", CategoryKind::Transfer).unwrap();
    let custom_exp =
        seed_custom_category(fx.family_id, &fx.owner, "Dining", CategoryKind::Expense).unwrap();
    let mut deleted_exp =
        seed_custom_category(fx.family_id, &fx.owner, "OldExp", CategoryKind::Expense).unwrap();
    soft_delete_category_seed(&mut deleted_exp, &fx.owner).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        sys_inc.clone(),
        sys_trf.clone(),
        custom_exp.clone(),
        deleted_exp.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    for uri in ["/categories", "/categories?include_deleted=false"] {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["items"].as_array().unwrap().len(), 3);
    }

    let req = get_req(
        "/categories?include_deleted=true",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    let del_item = items
        .iter()
        .find(|i| i["id"] == deleted_exp.id().to_string())
        .unwrap();
    assert!(del_item["deleted_at"].as_str().is_some());

    let req = get_req(
        "/categories?kind=expense",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![custom_exp.id().to_string()]);

    let req = get_req(
        "/categories?kind=expense&include_deleted=true",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    for bad_uri in [
        "/categories?kind=invalid",
        "/categories?kind=",
        "/categories?include_deleted=maybe",
        "/categories?include_deleted=1",
        "/categories?include_deleted=",
    ] {
        let req = get_req(bad_uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY_PARAM",
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn category_mutations_role_matrix_all_seven_actors() {
    let fx = RoleMatrixFixture::new();
    let custom_a =
        seed_custom_category(fx.family_id, &fx.owner, "Cat A", CategoryKind::Expense).unwrap();
    let custom_b =
        seed_custom_category(fx.family_id, &fx.owner, "Cat B", CategoryKind::Expense).unwrap();
    let custom_c =
        seed_custom_category(fx.family_id, &fx.owner, "Cat C", CategoryKind::Expense).unwrap();
    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        custom_a.clone(),
        custom_b.clone(),
        custom_c.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let allowed = [&fx.owner, &fx.member, &fx.guest_record_any];
    let denied = [
        &fx.child,
        &fx.guest_none,
        &fx.guest_view,
        &fx.guest_record_own,
    ];

    for actor in allowed {
        let create_body = json!({"name": "Created", "kind": "expense"}).to_string();
        let req = post_req(
            "/categories",
            actor.user_id,
            &fx.family_header(),
            &create_body,
        )
        .unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);

        let put_body = json!({"name": "Renamed"}).to_string();
        let req = put_req(
            &format!("/categories/{}", custom_a.id()),
            actor.user_id,
            &fx.family_header(),
            &put_body,
        )
        .unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }

    for actor in denied {
        let create_body = json!({"name": "Denied", "kind": "expense"}).to_string();
        let req = post_req(
            "/categories",
            actor.user_id,
            &fx.family_header(),
            &create_body,
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();

        let put_body = json!({"name": "Denied"}).to_string();
        let req = put_req(
            &format!("/categories/{}", custom_a.id()),
            actor.user_id,
            &fx.family_header(),
            &put_body,
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();

        let req = delete_req(
            &format!("/categories/{}", custom_a.id()),
            actor.user_id,
            &fx.family_header(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    for (actor, target) in [
        (&fx.owner, custom_a.id()),
        (&fx.member, custom_b.id()),
        (&fx.guest_record_any, custom_c.id()),
    ] {
        let req = delete_req(
            &format!("/categories/{target}"),
            actor.user_id,
            &fx.family_header(),
        )
        .unwrap();
        assert_eq!(
            send(app.clone(), req).await.unwrap().status,
            StatusCode::NO_CONTENT
        );
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn custom_category_crud_system_protection_and_error_codes() {
    let fx = RoleMatrixFixture::new();
    let system_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let other_cat =
        seed_custom_category(fx.other_family_id, &fx.owner, "Other", CategoryKind::Income).unwrap();
    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        system_cat.clone(),
        other_cat.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        Arc::clone(&cat_repo),
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    // Create custom category -> 201 Created, 0 events
    let create = json!({
        "name": "Coffee Shops",
        "kind": "expense",
        "icon": "coffee",
        "color": "#aa5500"
    });
    let req = post_req(
        "/categories",
        fx.owner.user_id,
        &fx.family_header(),
        &create.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["family_id"], fx.family_id.to_string());
    assert_eq!(body["is_system"], false);
    assert_eq!(body["name"], "Coffee Shops");
    assert_eq!(body["kind"], "expense");
    assert_eq!(body["icon"], "coffee");
    assert_eq!(body["color"], "#AA5500");
    assert!(body["deleted_at"].is_null());
    let created_id: CategoryId = body["id"].as_str().unwrap().parse().unwrap();

    // Update custom category -> 200 OK
    let update = json!({"name": "Cafes", "icon": null, "color": "#11aa22"});
    let req = put_req(
        &format!("/categories/{created_id}"),
        fx.member.user_id,
        &fx.family_header(),
        &update.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["name"], "Cafes");
    assert_eq!(body["kind"], "expense");
    assert!(body["icon"].is_null());
    assert_eq!(body["color"], "#11AA22");

    // Soft-delete custom category -> 204 No Content
    let req = delete_req(
        &format!("/categories/{created_id}"),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    let resp = send(app.clone(), req).await.unwrap();
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    assert!(resp.body.is_empty());
    assert_security_headers(&resp.headers).unwrap();
    assert!(
        cat_repo
            .stored_category(created_id)
            .await
            .unwrap()
            .is_deleted()
    );

    // Repeat PUT & DELETE on soft-deleted custom category -> 410 CATEGORY_DELETED
    let req = put_req(
        &format!("/categories/{created_id}"),
        fx.owner.user_id,
        &fx.family_header(),
        &update.to_string(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "CATEGORY_DELETED")
        .await
        .unwrap();
    let req = delete_req(
        &format!("/categories/{created_id}"),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "CATEGORY_DELETED")
        .await
        .unwrap();

    // System category is read-only -> 409 CANNOT_MODIFY_SYSTEM_CATEGORY
    let sys_uri = format!("/categories/{}", system_cat.id());
    let req = put_req(
        &sys_uri,
        fx.owner.user_id,
        &fx.family_header(),
        &update.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::CONFLICT,
        "CANNOT_MODIFY_SYSTEM_CATEGORY",
    )
    .await
    .unwrap();
    let req = delete_req(&sys_uri, fx.owner.user_id, &fx.family_header()).unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::CONFLICT,
        "CANNOT_MODIFY_SYSTEM_CATEGORY",
    )
    .await
    .unwrap();

    // Invalid UUID -> 400 INVALID_CATEGORY_ID
    let req = put_req(
        "/categories/not-a-uuid",
        fx.owner.user_id,
        &fx.family_header(),
        &update.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::BAD_REQUEST,
        "INVALID_CATEGORY_ID",
    )
    .await
    .unwrap();
    let req = delete_req(
        "/categories/not-a-uuid",
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::BAD_REQUEST,
        "INVALID_CATEGORY_ID",
    )
    .await
    .unwrap();

    // Missing or other-family category -> 404 CATEGORY_NOT_FOUND
    for missing in [CategoryId::new_v4(), other_cat.id()] {
        let uri = format!("/categories/{missing}");
        let req = put_req(
            &uri,
            fx.owner.user_id,
            &fx.family_header(),
            &update.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::NOT_FOUND,
            "CATEGORY_NOT_FOUND",
        )
        .await
        .unwrap();
        let req = delete_req(&uri, fx.owner.user_id, &fx.family_header()).unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::NOT_FOUND,
            "CATEGORY_NOT_FOUND",
        )
        .await
        .unwrap();
    }

    // VO validation errors on POST /categories
    for (bad_payload, code) in [
        (
            json!({"name": "   ", "kind": "expense"}),
            "INVALID_CATEGORY_NAME",
        ),
        (
            json!({"name": "Food", "kind": "expense", "icon": ""}),
            "INVALID_CATEGORY_ICON",
        ),
        (
            json!({"name": "Food", "kind": "expense", "color": "red"}),
            "INVALID_HEX_COLOR",
        ),
    ] {
        let req = post_req(
            "/categories",
            fx.owner.user_id,
            &fx.family_header(),
            &bad_payload.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, code)
            .await
            .unwrap();
    }

    let bad_json = post_req(
        "/categories",
        fx.owner.user_id,
        &fx.family_header(),
        "{broken",
    )
    .unwrap();
    assert_problem(app, bad_json, StatusCode::BAD_REQUEST, "INVALID_JSON")
        .await
        .unwrap();
    assert!(spy.events().await.is_empty());
}

// ─── Transactions: Recording All 4 Kinds, Validation & Idempotency ───────────

#[tokio::test]
async fn post_transactions_records_income_expense_transfer_and_cash_withdrawal() {
    let fx = RoleMatrixFixture::new();
    let checking = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let savings = seed_account_access(&fx.owner, AccountKind::DebitCard, "USD", false).unwrap();
    let cash = seed_account_access(&fx.owner, AccountKind::Cash, "USD", false).unwrap();
    let eur_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "EUR", false).unwrap();
    let inc_cat = seed_system_category("Salary", CategoryKind::Income).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let trf_cat = seed_system_category("Internal Transfer", CategoryKind::Transfer).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        inc_cat.clone(),
        exp_cat.clone(),
        trf_cat.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, checking.clone()),
            (fx.family_id, savings.clone()),
            (fx.family_id, cash.clone()),
            (fx.family_id, eur_card.clone()),
        ],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    // 1. Income
    let inc_key = Uuid::new_v4();
    let inc_body = json!({
        "kind": "income",
        "amount": {"amount": "2500.00", "currency": "USD"},
        "destination_account_id": checking.account_id,
        "category_id": inc_cat.id(),
        "tags": ["payroll", " payroll "],
        "description": "  Monthly salary  ",
        "occurred_at": "2026-11-30T09:00:00Z",
        "idempotency_key": inc_key
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &inc_body.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    let tx_id: TransactionId = body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(tx_id.as_uuid().get_version_num(), 7);
    assert_eq!(body["kind"], "income");
    assert_eq!(body["recorded_by"], fx.owner.member_id.to_string());
    assert!(body["source_account_id"].is_null());
    assert_eq!(
        body["destination_account_id"],
        checking.account_id.to_string()
    );
    assert_eq!(body["tags"], json!(["payroll"]));
    assert_eq!(body["description"], "Monthly salary");
    assert!(body["implied_rate"].is_null());
    assert!(body["fx_spread"].is_null());

    // 2. Expense
    let exp_body = json!({
        "kind": "expense",
        "amount": {"amount": "45.50", "currency": "USD"},
        "source_account_id": checking.account_id,
        "category_id": exp_cat.id(),
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.member.user_id,
        &fx.family_header(),
        &exp_body.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["kind"], "expense");
    assert_eq!(body["source_account_id"], checking.account_id.to_string());
    assert!(body["destination_account_id"].is_null());

    // 3. Same-currency Transfer (category_id omitted)
    let trf_body = json!({
        "kind": "transfer",
        "amount": {"amount": "300.00", "currency": "USD"},
        "source_account_id": checking.account_id,
        "destination_account_id": savings.account_id,
        "occurred_at": "2026-11-30T11:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &trf_body.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["kind"], "transfer");
    assert!(body["category_id"].is_null());
    assert!(body["destination_amount"].is_null());
    assert!(body["implied_rate"].is_null());

    // 4. CashWithdrawal (Non-Cash -> Cash, optional Transfer category)
    let cw_body = json!({
        "kind": "cash_withdrawal",
        "amount": {"amount": "100.00", "currency": "USD"},
        "source_account_id": savings.account_id,
        "destination_account_id": cash.account_id,
        "category_id": trf_cat.id(),
        "occurred_at": "2026-11-30T12:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &cw_body.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["kind"], "cash_withdrawal");
    assert_eq!(body["category_id"], trf_cat.id().to_string());

    // 5. Cross-currency Transfer (computes implied_rate)
    let fx_trf_body = json!({
        "kind": "transfer",
        "amount": {"amount": "200.00", "currency": "USD"},
        "destination_amount": {"amount": "180.00", "currency": "EUR"},
        "source_account_id": checking.account_id,
        "destination_account_id": eur_card.account_id,
        "occurred_at": "2026-11-30T13:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &fx_trf_body.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["implied_rate"], "0.9");

    let events = spy.events().await;
    assert_eq!(events.len(), 5);
    assert!(matches!(
        &events[0],
        DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
            family_id,
            transaction_id,
            kind: TransactionKind::Income,
            ..
        }) if *family_id == fx.family_id && *transaction_id == tx_id
    ));
}

#[tokio::test]
async fn post_transactions_role_matrix_all_seven_actors_own_and_other_accounts() {
    let fx = RoleMatrixFixture::new();
    let owner_acc = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let child_acc = seed_account_access(&fx.child, AccountKind::Cash, "USD", false).unwrap();
    let child_acc2 = seed_account_access(&fx.child, AccountKind::DebitCard, "USD", false).unwrap();
    let guest_own_acc =
        seed_account_access(&fx.guest_record_own, AccountKind::Cash, "USD", false).unwrap();
    let exp_cat = seed_system_category("Snacks", CategoryKind::Expense).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, owner_acc.clone()),
            (fx.family_id, child_acc.clone()),
            (fx.family_id, child_acc2.clone()),
            (fx.family_id, guest_own_acc.clone()),
        ],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    // Recording on owner's account: Owner, Member, Guest([RecordAnyTransaction]) allowed
    for allowed in [&fx.owner, &fx.member, &fx.guest_record_any] {
        let body = expense_payload(owner_acc.account_id, exp_cat.id(), "12.00");
        let req = post_req(
            "/transactions",
            allowed.user_id,
            &fx.family_header(),
            &body.to_string(),
        )
        .unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
    }

    // Recording on owner's account: Child, Guest([]), Guest([ViewAll]), Guest([RecordOwn]) denied
    for denied in [
        &fx.child,
        &fx.guest_none,
        &fx.guest_view,
        &fx.guest_record_own,
    ] {
        let body = expense_payload(owner_acc.account_id, exp_cat.id(), "12.00");
        let req = post_req(
            "/transactions",
            denied.user_id,
            &fx.family_header(),
            &body.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    // Child & Guest([RecordOwnTransactions]) CAN record on their OWN accounts
    for (actor, own_acc) in [
        (&fx.child, child_acc.account_id),
        (&fx.guest_record_own, guest_own_acc.account_id),
    ] {
        let body = expense_payload(own_acc, exp_cat.id(), "5.00");
        let req = post_req(
            "/transactions",
            actor.user_id,
            &fx.family_header(),
            &body.to_string(),
        )
        .unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
    }

    // Child can transfer between two own accounts, but NOT if either leg belongs to Owner
    let own_trf = json!({
        "kind": "transfer",
        "amount": {"amount": "10.00", "currency": "USD"},
        "source_account_id": child_acc2.account_id,
        "destination_account_id": child_acc.account_id,
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.child.user_id,
        &fx.family_header(),
        &own_trf.to_string(),
    )
    .unwrap();
    assert_eq!(
        send_json(app.clone(), req).await.unwrap().0,
        StatusCode::CREATED
    );

    let cross_owner_trf = json!({
        "kind": "transfer",
        "amount": {"amount": "10.00", "currency": "USD"},
        "source_account_id": child_acc.account_id,
        "destination_account_id": owner_acc.account_id,
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.child.user_id,
        &fx.family_header(),
        &cross_owner_trf.to_string(),
    )
    .unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
    assert_eq!(spy.events().await.len(), 6);
}

#[tokio::test]
async fn post_transactions_enforces_domain_invariants_404_410_and_422() {
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let debit = seed_account_access(&fx.owner, AccountKind::DebitCard, "USD", false).unwrap();
    let eur_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "EUR", false).unwrap();
    let cash = seed_account_access(&fx.owner, AccountKind::Cash, "USD", false).unwrap();
    let cash2 = seed_account_access(&fx.owner, AccountKind::Cash, "USD", false).unwrap();
    let deleted_acc = seed_account_access(&fx.owner, AccountKind::DebitCard, "USD", true).unwrap();
    let other_acc = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();

    let inc_cat = seed_system_category("Salary", CategoryKind::Income).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let mut deleted_cat =
        seed_custom_category(fx.family_id, &fx.owner, "Old", CategoryKind::Expense).unwrap();
    soft_delete_category_seed(&mut deleted_cat, &fx.owner).unwrap();
    let other_cat = seed_custom_category(
        fx.other_family_id,
        &fx.owner,
        "Other",
        CategoryKind::Expense,
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        inc_cat.clone(),
        exp_cat.clone(),
        deleted_cat.clone(),
        other_cat.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, bank.clone()),
            (fx.family_id, debit.clone()),
            (fx.family_id, eur_card.clone()),
            (fx.family_id, cash.clone()),
            (fx.family_id, cash2.clone()),
            (fx.family_id, deleted_acc.clone()),
            (fx.other_family_id, other_acc.clone()),
        ],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let cases: Vec<(Value, StatusCode, &str)> = vec![
        // Same-account transfer & cash withdrawal
        (
            json!({
                "kind": "transfer", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "destination_account_id": bank.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "SAME_ACCOUNT_TRANSFER",
        ),
        // Invalid cash withdrawal accounts (Cash -> Cash, Cash -> Bank, Bank -> Bank)
        (
            json!({
                "kind": "cash_withdrawal", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": cash.account_id, "destination_account_id": cash2.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CASH_WITHDRAWAL_ACCOUNTS",
        ),
        (
            json!({
                "kind": "cash_withdrawal", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": cash.account_id, "destination_account_id": bank.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CASH_WITHDRAWAL_ACCOUNTS",
        ),
        (
            json!({
                "kind": "cash_withdrawal", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "destination_account_id": debit.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CASH_WITHDRAWAL_ACCOUNTS",
        ),
        // Cross-currency destination_amount missing or mismatched currency
        (
            json!({
                "kind": "transfer", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "destination_account_id": eur_card.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CROSS_CURRENCY_DESTINATION_REQUIRED",
        ),
        (
            json!({
                "kind": "transfer", "amount": {"amount": "10.00", "currency": "USD"},
                "destination_amount": {"amount": "9.00", "currency": "GBP"},
                "source_account_id": bank.account_id, "destination_account_id": eur_card.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CURRENCY_MISMATCH",
        ),
        // Category kind mismatch (wrong kind or missing on Income/Expense, or non-transfer on Transfer)
        (
            json!({
                "kind": "expense", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "category_id": inc_cat.id(),
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CATEGORY_KIND_MISMATCH",
        ),
        (
            json!({
                "kind": "income", "amount": {"amount": "10.00", "currency": "USD"},
                "destination_account_id": bank.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CATEGORY_KIND_MISMATCH",
        ),
        (
            json!({
                "kind": "transfer", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "destination_account_id": cash.account_id,
                "category_id": exp_cat.id(),
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CATEGORY_KIND_MISMATCH",
        ),
        // Deleted account / category -> 410 Gone
        (
            expense_payload(deleted_acc.account_id, exp_cat.id(), "10.00"),
            StatusCode::GONE,
            "ACCOUNT_DELETED",
        ),
        (
            expense_payload(bank.account_id, deleted_cat.id(), "10.00"),
            StatusCode::GONE,
            "CATEGORY_DELETED",
        ),
        // Missing or cross-family account / category -> 404 Not Found
        (
            expense_payload(AccountId::new_v4(), exp_cat.id(), "10.00"),
            StatusCode::NOT_FOUND,
            "ACCOUNT_NOT_FOUND",
        ),
        (
            expense_payload(other_acc.account_id, exp_cat.id(), "10.00"),
            StatusCode::NOT_FOUND,
            "ACCOUNT_NOT_FOUND",
        ),
        (
            expense_payload(bank.account_id, CategoryId::new_v4(), "10.00"),
            StatusCode::NOT_FOUND,
            "CATEGORY_NOT_FOUND",
        ),
        (
            expense_payload(bank.account_id, other_cat.id(), "10.00"),
            StatusCode::NOT_FOUND,
            "CATEGORY_NOT_FOUND",
        ),
        // Forbidden kinds on POST /transactions
        (
            json!({
                "kind": "reversal", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        ),
        (
            json!({
                "kind": "loan_payment", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        ),
        // Leg shape & destination_amount guards
        (
            json!({
                "kind": "income", "amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "destination_account_id": cash.account_id,
                "category_id": inc_cat.id(),
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        ),
        (
            json!({
                "kind": "income", "amount": {"amount": "10.00", "currency": "USD"},
                "destination_amount": {"amount": "10.00", "currency": "USD"},
                "destination_account_id": bank.account_id, "category_id": inc_cat.id(),
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "SAME_CURRENCY_DESTINATION_FORBIDDEN",
        ),
        (
            json!({
                "kind": "transfer", "amount": {"amount": "10.00", "currency": "USD"},
                "destination_amount": {"amount": "10.00", "currency": "USD"},
                "source_account_id": bank.account_id, "destination_account_id": cash.account_id,
                "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            "SAME_CURRENCY_DESTINATION_FORBIDDEN",
        ),
    ];

    for (payload, expected_status, expected_code) in cases {
        let req = post_req(
            "/transactions",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, expected_status, expected_code)
            .await
            .unwrap();
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_transactions_enforces_positive_money_numeric_19_4_tags_and_description() {
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, bank.clone())],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    // Non-positive amounts -> 422 NON_POSITIVE_AMOUNT
    for amt in ["0", "0.00", "-10.50"] {
        let payload = expense_payload(bank.account_id, exp_cat.id(), amt);
        let req = post_req(
            "/transactions",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            "NON_POSITIVE_AMOUNT",
        )
        .await
        .unwrap();
    }

    // NUMERIC(19,4) magnitude/scale & malformed decimal -> 422 INVARIANT_VIOLATION (amount & destination_amount)
    for amt in ["1000000000000000", "0.00001", "10.12345", "not-a-decimal"] {
        let payload = expense_payload(bank.account_id, exp_cat.id(), amt);
        let req = post_req(
            "/transactions",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        )
        .await
        .unwrap();

        let dest_payload = json!({
            "kind": "transfer",
            "amount": {"amount": "10.00", "currency": "USD"},
            "destination_amount": {"amount": amt, "currency": "EUR"},
            "source_account_id": bank.account_id,
            "destination_account_id": AccountId::new_v4(),
            "occurred_at": "2026-11-30T10:00:00Z",
            "idempotency_key": Uuid::new_v4()
        });
        let req = post_req(
            "/transactions",
            fx.owner.user_id,
            &fx.family_header(),
            &dest_payload.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        )
        .await
        .unwrap();
    }

    // Too many tags (> 20) -> 422 TOO_MANY_TAGS
    let many_tags: Vec<String> = (0..21).map(|i| format!("tag-{i}")).collect();
    let payload = json!({
        "kind": "expense", "amount": {"amount": "15.00", "currency": "USD"},
        "source_account_id": bank.account_id, "category_id": exp_cat.id(),
        "tags": many_tags,
        "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "TOO_MANY_TAGS",
    )
    .await
    .unwrap();

    // Invalid tag & invalid description
    let bad_tag = json!({
        "kind": "expense", "amount": {"amount": "15.00", "currency": "USD"},
        "source_account_id": bank.account_id, "category_id": exp_cat.id(),
        "tags": ["   "],
        "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &bad_tag.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_TAG",
    )
    .await
    .unwrap();

    let bad_desc = json!({
        "kind": "expense", "amount": {"amount": "15.00", "currency": "USD"},
        "source_account_id": bank.account_id, "category_id": exp_cat.id(),
        "description": "   ",
        "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &bad_desc.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_DESCRIPTION",
    )
    .await
    .unwrap();

    let bad_json = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        "{invalid",
    )
    .unwrap();
    assert_problem(
        app.clone(),
        bad_json,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await
    .unwrap();

    // ADR-0025 rule 7: unknown fields are rejected, at the top level and inside `MoneyInput`.
    let mut top_level_extra = expense_payload(AccountId::new_v4(), exp_cat.id(), "15.00");
    top_level_extra["note"] = json!("x");
    let mut nested_extra = expense_payload(AccountId::new_v4(), exp_cat.id(), "15.00");
    nested_extra["amount"]["fee"] = json!("1.00");
    for (payload, field) in [(top_level_extra, "note"), (nested_extra, "fee")] {
        let req = post_req(
            "/transactions",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "INVALID_JSON");
        let expected = format!("unknown field `{field}`");
        assert!(
            body["detail"]
                .as_str()
                .is_some_and(|d| d.contains(&expected)),
            "detail should name `{field}`: {body}"
        );
    }

    // A well-formed UUID of the wrong version is rejected at deserialization (AccountId is v4).
    let wrong_version_account = json!({
        "kind": "expense", "amount": {"amount": "15.00", "currency": "USD"},
        "source_account_id": Uuid::now_v7(), "category_id": exp_cat.id(),
        "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &wrong_version_account.to_string(),
    )
    .unwrap();
    assert_problem(app, req, StatusCode::BAD_REQUEST, "INVALID_JSON")
        .await
        .unwrap();
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_transactions_idempotency_replay_200_zero_new_events_and_conflict_409() {
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, bank.clone())],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        Arc::clone(&tx_repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let key = Uuid::new_v4();
    let first_payload = json!({
        "kind": "expense",
        "amount": {"amount": "42.50", "currency": "USD"},
        "source_account_id": bank.account_id,
        "category_id": exp_cat.id(),
        "tags": ["groceries"],
        "description": "Weekly shop",
        "occurred_at": "2026-11-30T10:15:30.123456789Z",
        "idempotency_key": key
    });

    // 1. Initial POST -> 201 Created, 1 TransactionRecorded event
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &first_payload.to_string(),
    )
    .unwrap();
    let (status, headers, created_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(created_body["occurred_at"], "2026-11-30T10:15:30.123456Z");
    assert_eq!(spy.events().await.len(), 1);
    assert_eq!(tx_repo.stored_count().await, 1);

    // 2. Exact replay (including sub-microsecond timestamp normalization!) -> 200 OK, 0 new events
    let replay_payload = json!({
        "kind": "expense",
        "amount": {"amount": "42.50", "currency": "USD"},
        "source_account_id": bank.account_id,
        "category_id": exp_cat.id(),
        "tags": ["groceries"],
        "description": "Weekly shop",
        "occurred_at": "2026-11-30T10:15:30.123456999Z",
        "idempotency_key": key
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &replay_payload.to_string(),
    )
    .unwrap();
    let (status, headers, replayed_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(replayed_body["id"], created_body["id"]);
    assert_eq!(replayed_body, created_body);
    assert_eq!(spy.events().await.len(), 1);
    assert_eq!(tx_repo.stored_count().await, 1);

    // 3. Modified payload with same idempotency_key -> 409 IDEMPOTENCY_CONFLICT, 0 new events
    let conflict_payload = json!({
        "kind": "expense",
        "amount": {"amount": "99.99", "currency": "USD"},
        "source_account_id": bank.account_id,
        "category_id": exp_cat.id(),
        "tags": ["groceries"],
        "description": "Weekly shop",
        "occurred_at": "2026-11-30T10:15:30.123456Z",
        "idempotency_key": key
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &conflict_payload.to_string(),
    )
    .unwrap();
    assert_problem(app, req, StatusCode::CONFLICT, "IDEMPOTENCY_CONFLICT")
        .await
        .unwrap();
    assert_eq!(spy.events().await.len(), 1);
    assert_eq!(tx_repo.stored_count().await, 1);
}

#[tokio::test]
async fn post_transactions_repo_failure_500_sanitized_and_best_effort_publish_failure_returns_201()
{
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let failing_tx_repo = Arc::new(InMemoryTransactionRepo::failing_on_write(
        vec![(fx.family_id, bank.clone())],
        cat_repo.shared_store(),
        "secret dsql connection timeout",
    ));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        Arc::clone(&cat_repo),
        failing_tx_repo,
        Arc::clone(&membership),
        Arc::clone(&spy),
    );

    let payload = expense_payload(bank.account_id, exp_cat.id(), "20.00");
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let body = assert_problem(
        app,
        req,
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
    )
    .await
    .unwrap();
    assert!(!body["detail"].as_str().unwrap().contains("secret dsql"));
    assert!(spy.events().await.is_empty());

    let ok_tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, bank.clone())],
        cat_repo.shared_store(),
    ));
    let failing_spy = Arc::new(SpyPublisher::failing("eventbridge down"));
    let app = test_app(cat_repo, ok_tx_repo, membership, failing_spy);

    let payload2 = expense_payload(bank.account_id, exp_cat.id(), "20.00");
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &payload2.to_string(),
    )
    .unwrap();
    let (status, headers, _) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
}

#[tokio::test]
async fn auth_middleware_rejects_missing_claims_headers_and_non_members() {
    let fx = RoleMatrixFixture::new();
    let cat_repo = Arc::new(InMemoryCategoryRepo::default());
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    let no_claims = get_req("/categories", None, Some(&fx.family_header())).unwrap();
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap();

    let no_header = get_req("/categories", Some(fx.owner.user_id), None).unwrap();
    assert_problem(
        app.clone(),
        no_header,
        StatusCode::BAD_REQUEST,
        "MISSING_FAMILY_ID",
    )
    .await
    .unwrap();

    let v7_family = Uuid::now_v7().to_string();
    for raw_header in ["not-a-uuid", v7_family.as_str()] {
        let bad_header = get_req("/categories", Some(fx.owner.user_id), Some(raw_header)).unwrap();
        assert_problem(
            app.clone(),
            bad_header,
            StatusCode::BAD_REQUEST,
            "INVALID_FAMILY_ID",
        )
        .await
        .unwrap();
    }

    let outsider = get_req(
        "/categories",
        Some(fx.outsider_user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        outsider,
        StatusCode::FORBIDDEN,
        "USER_NOT_IN_FAMILY",
    )
    .await
    .unwrap();

    let removed = get_req(
        "/categories",
        Some(fx.removed_member.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(app, removed, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY")
        .await
        .unwrap();
}

// ─── Slice B3: Cross-Currency FX Enrichment & GET /transactions ──────────────

#[tokio::test]
async fn post_transactions_cross_currency_transfer_and_cash_withdrawal_fx_enrichment() {
    let fx = RoleMatrixFixture::new();
    let mdl_bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "MDL", false).unwrap();
    let mdl_cash = seed_account_access(&fx.owner, AccountKind::Cash, "MDL", false).unwrap();
    let eur_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "EUR", false).unwrap();
    let eur_cash = seed_account_access(&fx.owner, AccountKind::Cash, "EUR", false).unwrap();
    let gbp_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "GBP", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, mdl_bank.clone()),
            (fx.family_id, mdl_cash.clone()),
            (fx.family_id, eur_card.clone()),
            (fx.family_id, eur_cash.clone()),
            (fx.family_id, gbp_card.clone()),
        ],
        cat_repo.shared_store(),
    ));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture_with_currency(
        &fx, "MDL",
    ));
    let rate_reader =
        Arc::new(FakeExchangeRateReader::with_rates(&[("MDL", "EUR", dec!(19.20))]).unwrap());
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app_with_rates(
        cat_repo,
        tx_repo,
        Arc::clone(&membership),
        Arc::clone(&rate_reader),
        spy,
    );

    // 1. Single-currency POST makes ZERO currency / FX rate lookups
    let single = json!({
        "kind": "expense",
        "amount": {"amount": "50.00", "currency": "MDL"},
        "source_account_id": mdl_bank.account_id,
        "category_id": exp_cat.id(),
        "occurred_at": "2026-11-30T09:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &single.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert!(body["implied_rate"].is_null());
    assert!(body["fx_spread"].is_null());
    assert_eq!(membership.home_currency_call_count(), 0);
    assert_eq!(rate_reader.call_count(), 0);

    // 2. Cross-currency Transfer: 1950 MDL -> 100 EUR with 1 EUR = 19.20 MDL => fx_spread = 30.00 MDL
    let trf_key = Uuid::new_v4();
    let fx_trf = json!({
        "kind": "transfer",
        "amount": {"amount": "1950.00", "currency": "MDL"},
        "destination_amount": {"amount": "100.00", "currency": "EUR"},
        "source_account_id": mdl_bank.account_id,
        "destination_account_id": eur_card.account_id,
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": trf_key
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &fx_trf.to_string(),
    )
    .unwrap();
    let (status, headers, created_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert!(created_body["implied_rate"].as_str().is_some());
    assert_fx_spread(&created_body["fx_spread"], dec!(30.00), "MDL").unwrap();
    assert_eq!(membership.home_currency_call_count(), 1);
    assert_eq!(rate_reader.call_count(), 1);

    // Idempotent replay also returns identical implied_rate & fx_spread
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &fx_trf.to_string(),
    )
    .unwrap();
    let (status, _, replayed_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed_body, created_body);

    // 3. Cross-currency CashWithdrawal: 1950 MDL bank -> 100 EUR cash => fx_spread = 30.00 MDL
    let fx_cw = json!({
        "kind": "cash_withdrawal",
        "amount": {"amount": "1950.00", "currency": "MDL"},
        "destination_amount": {"amount": "100.00", "currency": "EUR"},
        "source_account_id": mdl_bank.account_id,
        "destination_account_id": eur_cash.account_id,
        "occurred_at": "2026-11-30T11:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &fx_cw.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert!(body["implied_rate"].as_str().is_some());
    assert_fx_spread(&body["fx_spread"], dec!(30.00), "MDL").unwrap();

    // 4. Missing exchange rate (GBP absent) => implied_rate populated, fx_spread: null
    let missing_rate_trf = json!({
        "kind": "transfer",
        "amount": {"amount": "200.00", "currency": "MDL"},
        "destination_amount": {"amount": "10.00", "currency": "GBP"},
        "source_account_id": mdl_bank.account_id,
        "destination_account_id": gbp_card.account_id,
        "occurred_at": "2026-11-30T12:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &missing_rate_trf.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["implied_rate"], "0.05");
    assert!(body["fx_spread"].is_null());

    // 5. Cross-currency & same-currency validation guards on Transfer & CashWithdrawal
    let invalid_cases = [
        (
            json!({
                "kind": "cash_withdrawal",
                "amount": {"amount": "100.00", "currency": "MDL"},
                "destination_amount": {"amount": "100.00", "currency": "MDL"},
                "source_account_id": mdl_bank.account_id,
                "destination_account_id": mdl_cash.account_id,
                "occurred_at": "2026-11-30T13:00:00Z",
                "idempotency_key": Uuid::new_v4()
            }),
            "SAME_CURRENCY_DESTINATION_FORBIDDEN",
        ),
        (
            json!({
                "kind": "cash_withdrawal",
                "amount": {"amount": "100.00", "currency": "MDL"},
                "source_account_id": mdl_bank.account_id,
                "destination_account_id": eur_cash.account_id,
                "occurred_at": "2026-11-30T13:00:00Z",
                "idempotency_key": Uuid::new_v4()
            }),
            "CROSS_CURRENCY_DESTINATION_REQUIRED",
        ),
        (
            json!({
                "kind": "transfer",
                "amount": {"amount": "100.00", "currency": "USD"},
                "destination_amount": {"amount": "90.00", "currency": "EUR"},
                "source_account_id": mdl_bank.account_id,
                "destination_account_id": eur_card.account_id,
                "occurred_at": "2026-11-30T13:00:00Z",
                "idempotency_key": Uuid::new_v4()
            }),
            "CURRENCY_MISMATCH",
        ),
        (
            json!({
                "kind": "cash_withdrawal",
                "amount": {"amount": "100.00", "currency": "MDL"},
                "destination_amount": {"amount": "90.00", "currency": "USD"},
                "source_account_id": mdl_bank.account_id,
                "destination_account_id": eur_cash.account_id,
                "occurred_at": "2026-11-30T13:00:00Z",
                "idempotency_key": Uuid::new_v4()
            }),
            "CURRENCY_MISMATCH",
        ),
    ];
    for (payload, expected_code) in invalid_cases {
        let req = post_req(
            "/transactions",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            expected_code,
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn get_transactions_keyset_pagination_tiebreaker_and_sentinel_truncation_before_fx() {
    let fx = RoleMatrixFixture::new();
    let mdl_bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "MDL", false).unwrap();
    let eur_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "EUR", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();

    let t_new = ts(2026, 11, 30, 14, 0, 0).unwrap();
    let t_tie = ts(2026, 11, 30, 12, 0, 0).unwrap();
    let t_old = ts(2026, 11, 30, 10, 0, 0).unwrap();

    // Three transactions share identical occurred_at (t_tie) with explicit distinct UUIDs
    let id_newest = TransactionId::from_uuid_unchecked(Uuid::from_u128(
        0x0190_0000_0000_7000_8000_0000_0000_0005,
    ));
    let id_tie_hi = TransactionId::from_uuid_unchecked(Uuid::from_u128(
        0x0190_0000_0000_7000_8000_0000_0000_0004,
    ));
    let id_tie_mid = TransactionId::from_uuid_unchecked(Uuid::from_u128(
        0x0190_0000_0000_7000_8000_0000_0000_0003,
    ));
    let id_tie_lo = TransactionId::from_uuid_unchecked(Uuid::from_u128(
        0x0190_0000_0000_7000_8000_0000_0000_0002,
    ));
    let id_oldest = TransactionId::from_uuid_unchecked(Uuid::from_u128(
        0x0190_0000_0000_7000_8000_0000_0000_0001,
    ));

    // Top 2 rows are single-currency; the 3rd row (sentinel for limit=2!) is cross-currency
    let tx_newest = seed_expense_tx(
        id_newest,
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        exp_cat.id(),
        dec!(10),
        "MDL",
        t_new,
    )
    .unwrap();
    let tx_tie_hi = seed_expense_tx(
        id_tie_hi,
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        exp_cat.id(),
        dec!(20),
        "MDL",
        t_tie,
    )
    .unwrap();
    let tx_tie_mid = seed_transfer_tx(
        id_tie_mid,
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        eur_card.account_id,
        dec!(1950),
        "MDL",
        Some((dec!(100), "EUR")),
        t_tie,
    )
    .unwrap();
    let tx_tie_lo = seed_expense_tx(
        id_tie_lo,
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        exp_cat.id(),
        dec!(40),
        "MDL",
        t_tie,
    )
    .unwrap();
    let tx_oldest = seed_expense_tx(
        id_oldest,
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        exp_cat.id(),
        dec!(50),
        "MDL",
        t_old,
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, mdl_bank), (fx.family_id, eur_card)],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![tx_oldest, tx_tie_mid, tx_newest, tx_tie_lo, tx_tie_hi])
        .await;

    let membership = Arc::new(InMemoryMembershipReader::from_fixture_with_currency(
        &fx, "MDL",
    ));
    let rate_reader =
        Arc::new(FakeExchangeRateReader::with_rates(&[("MDL", "EUR", dec!(19.20))]).unwrap());
    let app = test_app_with_rates(
        cat_repo,
        tx_repo,
        Arc::clone(&membership),
        Arc::clone(&rate_reader),
        Arc::new(SpyPublisher::new()),
    );

    // Page 1 (limit=2): contains only single-currency rows; sentinel #3 is cross-currency -> ZERO FX calls!
    let req = get_req(
        "/transactions?limit=2",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, headers, p1) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(
        extract_ids(&p1),
        vec![id_newest.to_string(), id_tie_hi.to_string()]
    );
    assert_eq!(p1["has_more"], true);
    let c1 = p1["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(membership.home_currency_call_count(), 0);
    assert_eq!(rate_reader.call_count(), 0);

    // Page 2 (limit=2): starts right after id_tie_hi with identical t_tie; includes cross-currency id_tie_mid
    let req = get_req(
        &format!("/transactions?limit=2&cursor={c1}"),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, p2) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        extract_ids(&p2),
        vec![id_tie_mid.to_string(), id_tie_lo.to_string()]
    );
    assert_eq!(p2["has_more"], true);
    let c2 = p2["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(
        p2["items"][0]["fx_spread"],
        json!({"amount": "30.00", "currency": "MDL"})
    );
    assert!(p2["items"][1]["fx_spread"].is_null());
    assert_eq!(membership.home_currency_call_count(), 1);
    assert_eq!(rate_reader.call_count(), 1);

    // Page 3 (final page): 1 item, has_more = false, next_cursor = null
    let req = get_req(
        &format!("/transactions?limit=2&cursor={c2}"),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, p3) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&p3), vec![id_oldest.to_string()]);
    assert_eq!(p3["has_more"], false);
    assert!(p3["next_cursor"].is_null());
    assert_eq!(membership.home_currency_call_count(), 1);
    assert_eq!(rate_reader.call_count(), 1);
}

#[tokio::test]
async fn get_transactions_fx_enrichment_deduplicates_rates_zero_n_plus_one() {
    let fx = RoleMatrixFixture::new();
    let mdl_bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "MDL", false).unwrap();
    let eur_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "EUR", false).unwrap();
    let usd_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "USD", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();

    let tx1 = seed_transfer_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        eur_card.account_id,
        dec!(1950),
        "MDL",
        Some((dec!(100), "EUR")),
        ts(2026, 11, 30, 12, 0, 0).unwrap(),
    )
    .unwrap();
    let tx2 = seed_transfer_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        eur_card.account_id,
        dec!(3900),
        "MDL",
        Some((dec!(200), "EUR")),
        ts(2026, 11, 30, 11, 0, 0).unwrap(),
    )
    .unwrap();
    let tx3 = seed_transfer_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        eur_card.account_id,
        usd_card.account_id,
        dec!(100),
        "EUR",
        Some((dec!(105), "USD")),
        ts(2026, 11, 30, 10, 0, 0).unwrap(),
    )
    .unwrap();
    let tx4 = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        mdl_bank.account_id,
        exp_cat.id(),
        dec!(80),
        "MDL",
        ts(2026, 11, 30, 9, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, mdl_bank),
            (fx.family_id, eur_card),
            (fx.family_id, usd_card),
        ],
        cat_repo.shared_store(),
    ));
    tx_repo.seed_transactions(vec![tx1, tx2, tx3, tx4]).await;

    let membership = Arc::new(InMemoryMembershipReader::from_fixture_with_currency(
        &fx, "MDL",
    ));
    let rate_reader = Arc::new(
        FakeExchangeRateReader::with_rates(&[
            ("MDL", "EUR", dec!(19.20)),
            ("MDL", "USD", dec!(17.80)),
        ])
        .unwrap(),
    );
    let app = test_app_with_rates(
        cat_repo,
        tx_repo,
        Arc::clone(&membership),
        Arc::clone(&rate_reader),
        Arc::new(SpyPublisher::new()),
    );

    let req = get_req(
        "/transactions",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(
        items[0]["fx_spread"],
        json!({"amount": "30.00", "currency": "MDL"})
    );
    assert_eq!(
        items[1]["fx_spread"],
        json!({"amount": "60.00", "currency": "MDL"})
    );
    // 100 * 19.20 - 105 * 17.80 = 1920.00 - 1869.00 = 51.00 MDL
    assert_eq!(
        items[2]["fx_spread"],
        json!({"amount": "51.00", "currency": "MDL"})
    );
    assert!(items[3]["fx_spread"].is_null());

    // Zero N+1: 1 home_currency call + exactly 2 distinct quote currency lookups (EUR, USD)
    assert_eq!(membership.home_currency_call_count(), 1);
    assert_eq!(rate_reader.call_count(), 2);
}

#[tokio::test]
async fn get_transactions_query_validation_error_codes() {
    let fx = RoleMatrixFixture::new();
    let cat_repo = Arc::new(InMemoryCategoryRepo::default());
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // Well-formed cursor whose tiebreaker id is not a TransactionId (v4 instead of v7).
    let forged = PageCursor {
        timestamp: Utc::now(),
        id: Uuid::new_v4(),
    }
    .encode();
    let forged_uri = format!("/transactions?cursor={forged}");
    let bad_cursors = [
        "/transactions?cursor=not-valid-base64!!",
        "/transactions?cursor=aW52YWxpZEpTT04",
        "/transactions?cursor=",
        forged_uri.as_str(),
    ];
    for uri in bad_cursors {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_CURSOR")
            .await
            .unwrap();
    }

    let bad_limits = [
        "/transactions?limit=0",
        "/transactions?limit=51",
        "/transactions?limit=-1",
        "/transactions?limit=abc",
        "/transactions?limit=",
    ];
    for uri in bad_limits {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::BAD_REQUEST,
            "INVALID_PAGE_LIMIT",
        )
        .await
        .unwrap();
    }

    let bad_params = [
        "/transactions?category=not-a-uuid",
        "/transactions?category=",
        "/transactions?account=not-a-uuid",
        "/transactions?account=",
        "/transactions?kind=unknown_kind",
        "/transactions?kind=",
        "/transactions?from=not-a-date",
        "/transactions?to=not-a-date",
        "/transactions?from=2026-12-02T00:00:00Z&to=2026-12-01T00:00:00Z",
        "/transactions?include_audit=maybe",
        "/transactions?include_audit=1",
        "/transactions?include_audit=",
    ];
    // Well-formed UUIDs of the wrong version (CategoryId and AccountId are v4).
    let wrong_version = [
        format!("/transactions?category={}", Uuid::now_v7()),
        format!("/transactions?account={}", Uuid::now_v7()),
    ];
    let bad_params = bad_params
        .into_iter()
        .chain(wrong_version.iter().map(String::as_str));
    for uri in bad_params {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY_PARAM",
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn get_transactions_filters_and_include_audit() {
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let cash = seed_account_access(&fx.owner, AccountKind::Cash, "USD", false).unwrap();
    let food_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let salary_cat = seed_system_category("Salary", CategoryKind::Income).unwrap();

    let id_orig = TransactionId::now_v7();
    let tx_orig = seed_expense_tx(
        id_orig,
        fx.family_id,
        fx.owner.member_id,
        bank.account_id,
        food_cat.id(),
        dec!(50),
        "USD",
        ts(2026, 11, 10, 10, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_rev = Transaction::reconstitute(TransactionParams {
        id: TransactionId::now_v7(),
        family_id: fx.family_id,
        recorded_by: fx.owner.member_id,
        kind: TransactionKind::Reversal,
        amount: PositiveMoney::new(dec!(50), CurrencyCode::try_new("USD").unwrap()).unwrap(),
        destination_amount: None,
        source_account_id: None,
        destination_account_id: Some(bank.account_id),
        category_id: Some(food_cat.id()),
        amendment_of_id: Some(id_orig),
        tags: vec![],
        description: None,
        occurred_at: ts(2026, 11, 10, 11, 0, 0).unwrap(),
        created_at: ts(2026, 11, 10, 11, 0, 0).unwrap(),
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    });
    let tx_corrected = Transaction::reconstitute(TransactionParams {
        id: TransactionId::now_v7(),
        family_id: fx.family_id,
        recorded_by: fx.owner.member_id,
        kind: TransactionKind::Expense,
        amount: PositiveMoney::new(dec!(55), CurrencyCode::try_new("USD").unwrap()).unwrap(),
        destination_amount: None,
        source_account_id: Some(bank.account_id),
        destination_account_id: None,
        category_id: Some(food_cat.id()),
        amendment_of_id: Some(id_orig),
        tags: vec![],
        description: None,
        occurred_at: ts(2026, 11, 10, 12, 0, 0).unwrap(),
        created_at: ts(2026, 11, 10, 12, 0, 0).unwrap(),
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    });
    let tx_income = Transaction::reconstitute(TransactionParams {
        id: TransactionId::now_v7(),
        family_id: fx.family_id,
        recorded_by: fx.owner.member_id,
        kind: TransactionKind::Income,
        amount: PositiveMoney::new(dec!(1000), CurrencyCode::try_new("USD").unwrap()).unwrap(),
        destination_amount: None,
        source_account_id: None,
        destination_account_id: Some(cash.account_id),
        category_id: Some(salary_cat.id()),
        amendment_of_id: None,
        tags: vec![],
        description: None,
        occurred_at: ts(2026, 11, 20, 10, 0, 0).unwrap(),
        created_at: ts(2026, 11, 20, 10, 0, 0).unwrap(),
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    });
    let tx_deleted = Transaction::reconstitute(TransactionParams {
        id: TransactionId::now_v7(),
        family_id: fx.family_id,
        recorded_by: fx.owner.member_id,
        kind: TransactionKind::Expense,
        amount: PositiveMoney::new(dec!(9), CurrencyCode::try_new("USD").unwrap()).unwrap(),
        destination_amount: None,
        source_account_id: Some(bank.account_id),
        destination_account_id: None,
        category_id: Some(food_cat.id()),
        amendment_of_id: None,
        tags: vec![],
        description: None,
        occurred_at: ts(2026, 11, 25, 10, 0, 0).unwrap(),
        created_at: ts(2026, 11, 25, 10, 0, 0).unwrap(),
        idempotency_key: Uuid::new_v4(),
        deleted_at: Some(ts(2026, 11, 26, 10, 0, 0).unwrap()),
        source: None,
    });
    let tx_other_family = seed_expense_tx(
        TransactionId::now_v7(),
        fx.other_family_id,
        fx.owner.member_id,
        bank.account_id,
        food_cat.id(),
        dec!(77),
        "USD",
        ts(2026, 11, 22, 10, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        food_cat.clone(),
        salary_cat.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, bank.clone()), (fx.family_id, cash.clone())],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![
            tx_orig.clone(),
            tx_rev.clone(),
            tx_corrected.clone(),
            tx_income.clone(),
            tx_deleted,
            tx_other_family,
        ])
        .await;

    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // Default (include_audit=false): hides tx_orig & tx_rev, excludes deleted & other family
    for uri in ["/transactions", "/transactions?include_audit=false"] {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            extract_ids(&body),
            vec![tx_income.id().to_string(), tx_corrected.id().to_string()]
        );
    }

    // include_audit=true: returns tx_orig & tx_rev alongside tx_corrected & tx_income
    let req = get_req(
        "/transactions?include_audit=true",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        extract_ids(&body),
        vec![
            tx_income.id().to_string(),
            tx_corrected.id().to_string(),
            tx_rev.id().to_string(),
            tx_orig.id().to_string(),
        ]
    );

    // Filter by category
    let req = get_req(
        &format!("/transactions?category={}", food_cat.id()),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![tx_corrected.id().to_string()]);

    // Filter by destination account (cash)
    let req = get_req(
        &format!("/transactions?account={}", cash.account_id),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![tx_income.id().to_string()]);

    // Filter by kind=reversal with include_audit=true
    let req = get_req(
        "/transactions?kind=reversal&include_audit=true",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![tx_rev.id().to_string()]);

    // Filter by from/to (inclusive bounds including from == to)
    let req = get_req(
        "/transactions?from=2026-11-20T10:00:00Z&to=2026-11-20T10:00:00Z",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![tx_income.id().to_string()]);
}

#[tokio::test]
async fn get_transactions_role_matrix_all_seven_actors_and_auth_guards() {
    let fx = RoleMatrixFixture::new();
    let owner_bank =
        seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let member_card =
        seed_account_access(&fx.member, AccountKind::DebitCard, "USD", false).unwrap();
    let child_cash = seed_account_access(&fx.child, AccountKind::Cash, "USD", false).unwrap();
    let guest_own_cash =
        seed_account_access(&fx.guest_record_own, AccountKind::Cash, "USD", false).unwrap();
    let exp_cat = seed_system_category("Snacks", CategoryKind::Expense).unwrap();

    let tx_owner = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_bank.account_id,
        exp_cat.id(),
        dec!(100),
        "USD",
        ts(2026, 11, 30, 16, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_member = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.member.member_id,
        member_card.account_id,
        exp_cat.id(),
        dec!(60),
        "USD",
        ts(2026, 11, 30, 15, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_child_own = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.child.member_id,
        child_cash.account_id,
        exp_cat.id(),
        dec!(5),
        "USD",
        ts(2026, 11, 30, 14, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_allowance_to_child = seed_transfer_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_bank.account_id,
        child_cash.account_id,
        dec!(20),
        "USD",
        None,
        ts(2026, 11, 30, 13, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_guest_own = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.guest_record_own.member_id,
        guest_own_cash.account_id,
        exp_cat.id(),
        dec!(8),
        "USD",
        ts(2026, 11, 30, 12, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_allowance_to_guest = seed_transfer_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_bank.account_id,
        guest_own_cash.account_id,
        dec!(15),
        "USD",
        None,
        ts(2026, 11, 30, 11, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_guest_any = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.guest_record_any.member_id,
        owner_bank.account_id,
        exp_cat.id(),
        dec!(12),
        "USD",
        ts(2026, 11, 30, 10, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, owner_bank),
            (fx.family_id, member_card),
            (fx.family_id, child_cash),
            (fx.family_id, guest_own_cash),
        ],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![
            tx_owner.clone(),
            tx_member.clone(),
            tx_child_own.clone(),
            tx_allowance_to_child.clone(),
            tx_guest_own.clone(),
            tx_allowance_to_guest.clone(),
            tx_guest_any.clone(),
        ])
        .await;

    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // Owner, Member, Guest([ViewAllTransactions]) see ALL 7 transactions
    for actor in [&fx.owner, &fx.member, &fx.guest_view] {
        let req = get_req(
            "/transactions",
            Some(actor.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers).unwrap();
        assert_eq!(body["items"].as_array().unwrap().len(), 7);
    }

    // Child sees own recorded + inbound allowance transfer to own account only
    let req = get_req(
        "/transactions",
        Some(fx.child.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        extract_ids(&body),
        vec![
            tx_child_own.id().to_string(),
            tx_allowance_to_child.id().to_string(),
        ]
    );

    // Guest([RecordOwnTransactions]) sees own recorded + inbound transfer to own account only
    let req = get_req(
        "/transactions",
        Some(fx.guest_record_own.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        extract_ids(&body),
        vec![
            tx_guest_own.id().to_string(),
            tx_allowance_to_guest.id().to_string(),
        ]
    );

    // Guest([RecordAnyTransaction]) lacks ViewAllTransactions -> scoped to own recorded
    let req = get_req(
        "/transactions",
        Some(fx.guest_record_any.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![tx_guest_any.id().to_string()]);

    // Guest([]) -> 403 INSUFFICIENT_ROLE
    let req = get_req(
        "/transactions",
        Some(fx.guest_none.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();

    // Auth & tenant isolation guards on GET /transactions
    let no_claims = get_req("/transactions", None, Some(&fx.family_header())).unwrap();
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap();
    let no_family = get_req("/transactions", Some(fx.owner.user_id), None).unwrap();
    assert_problem(
        app.clone(),
        no_family,
        StatusCode::BAD_REQUEST,
        "MISSING_FAMILY_ID",
    )
    .await
    .unwrap();
    let outsider = get_req(
        "/transactions",
        Some(fx.outsider_user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(app, outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY")
        .await
        .unwrap();
}

// ─── Transactions: PUT 405, Amend & Soft-Delete (Slice B4) ───────────────────

#[tokio::test]
async fn put_transaction_always_returns_405_method_not_allowed_with_problem_details() {
    let fx = RoleMatrixFixture::new();
    let cat_repo = Arc::new(InMemoryCategoryRepo::default());
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let tx_id = TransactionId::now_v7();
    let body = json!({"amount": {"amount": "10.00", "currency": "USD"}}).to_string();

    for (uri, actor_id, family_hdr) in [
        (
            format!("/transactions/{tx_id}"),
            fx.owner.user_id,
            Some(fx.family_header()),
        ),
        (
            format!("/transactions/{tx_id}"),
            fx.guest_none.user_id,
            Some(fx.family_header()),
        ),
        (format!("/transactions/{tx_id}"), fx.owner.user_id, None),
        (
            "/transactions/not-a-uuid".to_owned(),
            fx.owner.user_id,
            Some(fx.family_header()),
        ),
    ] {
        let req = common::request_with_auth(
            axum::http::Method::PUT,
            &uri,
            Some(actor_id),
            family_hdr.as_deref(),
            Some(&body),
        )
        .unwrap();
        let problem = assert_problem(
            app.clone(),
            req,
            StatusCode::METHOD_NOT_ALLOWED,
            "METHOD_NOT_ALLOWED",
        )
        .await
        .unwrap();
        assert_eq!(problem["type"], "urn:home-harmony:error:method_not_allowed");
        assert_eq!(problem["title"], "Method Not Allowed");
    }

    let unauth = common::request_with_auth(
        axum::http::Method::PUT,
        &format!("/transactions/{tx_id}"),
        None,
        Some(&fx.family_header()),
        Some(&body),
    )
    .unwrap();
    assert_problem(app, unauth, StatusCode::UNAUTHORIZED, "MISSING_CLAIMS")
        .await
        .unwrap();
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_amend_single_currency_preserves_original_emits_pair_and_updates_audit_feed() {
    let fx = RoleMatrixFixture::new();
    let checking = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let orig_ts = ts(2026, 11, 28, 10, 0, 0).unwrap();
    let original = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        checking.account_id,
        exp_cat.id(),
        dec!(50.00),
        "USD",
        orig_ts,
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, checking.clone())],
        cat_repo.shared_store(),
    ));
    tx_repo.seed_transactions(vec![original.clone()]).await;
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let rate_reader =
        Arc::new(FakeExchangeRateReader::with_rates(&[("USD", "EUR", dec!(1.10))]).unwrap());
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app_with_rates(
        cat_repo,
        Arc::clone(&tx_repo),
        Arc::clone(&membership),
        Arc::clone(&rate_reader),
        Arc::clone(&spy),
    );

    let amend_key = Uuid::new_v4();
    let amend_body = json!({
        "kind": "expense",
        "amount": {"amount": "42.50", "currency": "USD"},
        "source_account_id": checking.account_id,
        "category_id": exp_cat.id(),
        "tags": ["groceries", "adjusted"],
        "description": "Fixed receipt total",
        "occurred_at": "2026-11-29T12:00:00Z",
        "idempotency_key": amend_key
    });
    let uri = format!("/transactions/{}/amend", original.id());
    let req = post_req(
        &uri,
        fx.owner.user_id,
        &fx.family_header(),
        &amend_body.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();

    let rev = &body["reversal"];
    let cor = &body["corrected"];
    let rev_id: TransactionId = rev["id"].as_str().unwrap().parse().unwrap();
    let cor_id: TransactionId = cor["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(rev_id.as_uuid().get_version_num(), 7);
    assert_eq!(cor_id.as_uuid().get_version_num(), 7);
    assert!(rev_id < cor_id);

    assert_eq!(rev["kind"], "reversal");
    assert_eq!(rev["amendment_of_id"], original.id().to_string());
    assert!(rev["source_account_id"].is_null());
    assert_eq!(
        rev["destination_account_id"],
        checking.account_id.to_string()
    );
    assert_eq!(rev["amount"]["amount"], "50.00");
    assert_eq!(rev["amount"]["currency"], "USD");
    assert!(rev["destination_amount"].is_null());
    // LD-19: the Reversal keeps the original's category and business date.
    assert_eq!(
        rev["category_id"],
        json!(original.category_id().map(|c| c.to_string()))
    );
    assert_eq!(
        rev["occurred_at"]
            .as_str()
            .map(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok()),
        Some(Some(original.occurred_at()))
    );
    assert_eq!(rev["tags"], json!([]));
    assert!(rev["description"].is_null());
    assert!(rev["implied_rate"].is_null());
    assert!(rev["fx_spread"].is_null());

    assert_eq!(cor["kind"], "expense");
    assert_eq!(cor["amendment_of_id"], original.id().to_string());
    assert_eq!(cor["source_account_id"], checking.account_id.to_string());
    assert!(cor["destination_account_id"].is_null());
    assert_eq!(cor["amount"]["amount"], "42.50");
    assert_eq!(cor["category_id"], exp_cat.id().to_string());
    assert_eq!(cor["tags"], json!(["groceries", "adjusted"]));
    assert_eq!(cor["description"], "Fixed receipt total");
    assert_eq!(cor["idempotency_key"], amend_key.to_string());
    // LD-19: Corrected carries the client's date; the Reversal stays on the original's date.
    assert_ne!(rev["occurred_at"], cor["occurred_at"]);
    assert!(cor["implied_rate"].is_null());
    assert!(cor["fx_spread"].is_null());

    // Single-currency fast path performs zero FX/currency lookups
    assert_eq!(membership.home_currency_call_count(), 0);
    assert_eq!(rate_reader.call_count(), 0);

    // Original row remains untouched (deleted_at == None)
    let stored_original = tx_repo.stored_transaction(original.id()).await.unwrap();
    assert!(stored_original.deleted_at().is_none());

    // SpyPublisher received [TransactionReversed, TransactionRecorded] in order
    let events = spy.events().await;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        DomainEvent::Ledger(LedgerEvent::TransactionReversed {
            family_id,
            amendment_of_id,
            reversal_transaction_id,
            corrected_transaction_id,
            ..
        }) if *family_id == fx.family_id
            && *amendment_of_id == original.id()
            && *reversal_transaction_id == rev_id
            && *corrected_transaction_id == cor_id
    ));
    assert!(matches!(
        &events[1],
        DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
            family_id,
            transaction_id,
            kind: TransactionKind::Expense,
            ..
        }) if *family_id == fx.family_id && *transaction_id == cor_id
    ));

    // Default GET /transactions hides original & reversal, showing only corrected
    let req = get_req(
        "/transactions",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, list_default) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&list_default), vec![cor_id.to_string()]);

    // ?include_audit=true shows Corrected above Reversal above Original
    let req = get_req(
        "/transactions?include_audit=true",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, list_audit) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        extract_ids(&list_audit),
        vec![
            cor_id.to_string(),
            rev_id.to_string(),
            original.id().to_string()
        ]
    );
}

#[tokio::test]
async fn post_amend_cross_currency_enriches_both_reversal_and_corrected_in_single_batch() {
    let fx = RoleMatrixFixture::new();
    let usd_bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let eur_card = seed_account_access(&fx.owner, AccountKind::DebitCard, "EUR", false).unwrap();
    let original = seed_transfer_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        usd_bank.account_id,
        eur_card.account_id,
        dec!(200.00),
        "USD",
        Some((dec!(180.00), "EUR")),
        ts(2026, 11, 29, 9, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::default());
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, usd_bank.clone()),
            (fx.family_id, eur_card.clone()),
        ],
        cat_repo.shared_store(),
    ));
    tx_repo.seed_transactions(vec![original.clone()]).await;
    let membership = Arc::new(InMemoryMembershipReader::from_fixture_with_currency(
        &fx, "USD",
    ));
    let rate_reader =
        Arc::new(FakeExchangeRateReader::with_rates(&[("USD", "EUR", dec!(1.10))]).unwrap());
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app_with_rates(
        cat_repo,
        tx_repo,
        Arc::clone(&membership),
        Arc::clone(&rate_reader),
        Arc::clone(&spy),
    );

    let amend_body = json!({
        "kind": "transfer",
        "amount": {"amount": "200.00", "currency": "USD"},
        "destination_amount": {"amount": "190.00", "currency": "EUR"},
        "source_account_id": usd_bank.account_id,
        "destination_account_id": eur_card.account_id,
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let uri = format!("/transactions/{}/amend", original.id());
    let req = post_req(
        &uri,
        fx.owner.user_id,
        &fx.family_header(),
        &amend_body.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();

    // Reversal swaps both accounts AND amounts (180 EUR -> 200 USD)
    let rev = &body["reversal"];
    assert_eq!(rev["kind"], "reversal");
    assert_eq!(rev["source_account_id"], eur_card.account_id.to_string());
    assert_eq!(
        rev["destination_account_id"],
        usd_bank.account_id.to_string()
    );
    assert_eq!(rev["amount"]["amount"], "180.00");
    assert_eq!(rev["amount"]["currency"], "EUR");
    assert_eq!(rev["destination_amount"]["amount"], "200.00");
    assert_eq!(rev["destination_amount"]["currency"], "USD");
    let expected_rev_rate = (dec!(200) / dec!(180)).normalize().to_string();
    assert_eq!(rev["implied_rate"], expected_rev_rate);
    // Reversal spread: 180 * 1.10 - 200 = 198 - 200 = -2 USD
    assert_fx_spread(&rev["fx_spread"], dec!(-2), "USD").unwrap();

    // Corrected: 200 USD -> 190 EUR (implied_rate = 0.95, spread = 200 - 190 * 1.10 = -9 USD)
    let cor = &body["corrected"];
    assert_eq!(cor["kind"], "transfer");
    assert_eq!(cor["implied_rate"], "0.95");
    assert_fx_spread(&cor["fx_spread"], dec!(-9), "USD").unwrap();

    // Single deduplicated batch: 1 home_currency lookup + 1 EUR rate lookup for both rows
    assert_eq!(membership.home_currency_call_count(), 1);
    assert_eq!(rate_reader.call_count(), 1);
    assert_eq!(spy.events().await.len(), 2);
}

#[tokio::test]
async fn post_amend_idempotency_replay_returns_200_with_zero_events_and_conflict_returns_409() {
    let fx = RoleMatrixFixture::new();
    let checking = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let original = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        checking.account_id,
        exp_cat.id(),
        dec!(50.00),
        "USD",
        ts(2026, 11, 28, 10, 0, 0).unwrap(),
    )
    .unwrap();
    let other_tx = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        checking.account_id,
        exp_cat.id(),
        dec!(25.00),
        "USD",
        ts(2026, 11, 28, 11, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, checking.clone())],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![original.clone(), other_tx.clone()])
        .await;
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        Arc::clone(&tx_repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let key = Uuid::new_v4();
    let payload = json!({
        "kind": "expense",
        "amount": {"amount": "45.00", "currency": "USD"},
        "source_account_id": checking.account_id,
        "category_id": exp_cat.id(),
        "tags": ["groceries"],
        "description": "Corrected amount",
        "occurred_at": "2026-11-29T10:00:00Z",
        "idempotency_key": key
    });
    let uri = format!("/transactions/{}/amend", original.id());

    // First call -> 201 Created, 2 events
    let req = post_req(
        &uri,
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, _, first_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(spy.events().await.len(), 2);
    assert_eq!(tx_repo.stored_count().await, 4);

    // Exact replay (even though original is now amended!) -> 200 OK, 0 duplicate events
    let req = post_req(
        &uri,
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, headers, replay_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(replay_body, first_body);
    assert_eq!(spy.events().await.len(), 2);
    assert_eq!(tx_repo.stored_count().await, 4);

    // Modified payload with same key -> 409 IDEMPOTENCY_CONFLICT
    let mut modified = payload.clone();
    modified["amount"]["amount"] = json!("46.00");
    let req = post_req(
        &uri,
        fx.owner.user_id,
        &fx.family_header(),
        &modified.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await
    .unwrap();

    // Same key targeting a different transaction -> 409 IDEMPOTENCY_CONFLICT
    let other_uri = format!("/transactions/{}/amend", other_tx.id());
    let req = post_req(
        &other_uri,
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    assert_problem(app, req, StatusCode::CONFLICT, "IDEMPOTENCY_CONFLICT")
        .await
        .unwrap();
    assert_eq!(spy.events().await.len(), 2);
}

#[tokio::test]
async fn post_amend_enforces_error_paths_400_404_409_410_422_and_500() {
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let deleted_acc = seed_account_access(&fx.owner, AccountKind::DebitCard, "USD", true).unwrap();
    let exp_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let mut deleted_cat =
        seed_custom_category(fx.family_id, &fx.owner, "OldExp", CategoryKind::Expense).unwrap();
    soft_delete_category_seed(&mut deleted_cat, &fx.owner).unwrap();

    let active_tx = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        bank.account_id,
        exp_cat.id(),
        dec!(30.00),
        "USD",
        ts(2026, 11, 28, 10, 0, 0).unwrap(),
    )
    .unwrap();
    let mut deleted_tx = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        bank.account_id,
        exp_cat.id(),
        dec!(20.00),
        "USD",
        ts(2026, 11, 28, 11, 0, 0).unwrap(),
    )
    .unwrap();
    deleted_tx
        .soft_delete(
            FamilyActor::new(fx.owner.member_id, fx.owner.role, &fx.owner.permissions),
            false,
            std::slice::from_ref(&bank),
        )
        .unwrap();
    let other_family_tx = seed_expense_tx(
        TransactionId::now_v7(),
        fx.other_family_id,
        fx.owner.member_id,
        bank.account_id,
        exp_cat.id(),
        dec!(15.00),
        "USD",
        ts(2026, 11, 28, 12, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        exp_cat.clone(),
        deleted_cat.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, bank.clone()),
            (fx.family_id, deleted_acc.clone()),
        ],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![
            active_tx.clone(),
            deleted_tx.clone(),
            other_family_tx.clone(),
        ])
        .await;
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        Arc::clone(&cat_repo),
        Arc::clone(&tx_repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let valid_body = expense_payload(bank.account_id, exp_cat.id(), "35.00");

    // 400 INVALID_TRANSACTION_ID & 400 INVALID_JSON
    let req = post_req(
        "/transactions/not-a-uuid/amend",
        fx.owner.user_id,
        &fx.family_header(),
        &valid_body.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::BAD_REQUEST,
        "INVALID_TRANSACTION_ID",
    )
    .await
    .unwrap();
    let req = post_req(
        &format!("/transactions/{}/amend", active_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        "{broken",
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_JSON")
        .await
        .unwrap();

    // 404 TRANSACTION_NOT_FOUND (missing & other family)
    for missing in [TransactionId::now_v7(), other_family_tx.id()] {
        let req = post_req(
            &format!("/transactions/{missing}/amend"),
            fx.owner.user_id,
            &fx.family_header(),
            &expense_payload(bank.account_id, exp_cat.id(), "35.00").to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::NOT_FOUND,
            "TRANSACTION_NOT_FOUND",
        )
        .await
        .unwrap();
    }

    // 410 TRANSACTION_DELETED
    let req = post_req(
        &format!("/transactions/{}/amend", deleted_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(bank.account_id, exp_cat.id(), "22.00").to_string(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "TRANSACTION_DELETED")
        .await
        .unwrap();

    // 410 ACCOUNT_DELETED & 410 CATEGORY_DELETED
    let req = post_req(
        &format!("/transactions/{}/amend", active_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(deleted_acc.account_id, exp_cat.id(), "35.00").to_string(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "ACCOUNT_DELETED")
        .await
        .unwrap();
    let req = post_req(
        &format!("/transactions/{}/amend", active_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(bank.account_id, deleted_cat.id(), "35.00").to_string(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "CATEGORY_DELETED")
        .await
        .unwrap();

    // 422 INVARIANT_VIOLATION for forbidden corrected kinds (reversal, loan_payment) & NUMERIC overflow
    for kind in ["reversal", "loan_payment"] {
        let bad = json!({
            "kind": kind,
            "amount": {"amount": "10.00", "currency": "USD"},
            "source_account_id": bank.account_id,
            "occurred_at": "2026-11-30T10:00:00Z",
            "idempotency_key": Uuid::new_v4()
        });
        let req = post_req(
            &format!("/transactions/{}/amend", active_tx.id()),
            fx.owner.user_id,
            &fx.family_header(),
            &bad.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        )
        .await
        .unwrap();
    }

    // Amend active_tx once so we obtain a Reversal row and an already-amended original
    let req = post_req(
        &format!("/transactions/{}/amend", active_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(bank.account_id, exp_cat.id(), "31.00").to_string(),
    )
    .unwrap();
    let (status, _, amended_body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    let reversal_id = amended_body["reversal"]["id"].as_str().unwrap();

    // 409 TRANSACTION_ALREADY_AMENDED on second amend with a new key
    let req = post_req(
        &format!("/transactions/{}/amend", active_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(bank.account_id, exp_cat.id(), "32.00").to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::CONFLICT,
        "TRANSACTION_ALREADY_AMENDED",
    )
    .await
    .unwrap();

    // 422 CANNOT_AMEND_REVERSAL when targeting the Reversal row
    let req = post_req(
        &format!("/transactions/{reversal_id}/amend"),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(bank.account_id, exp_cat.id(), "32.00").to_string(),
    )
    .unwrap();
    assert_problem(
        app,
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CANNOT_AMEND_REVERSAL",
    )
    .await
    .unwrap();
    assert_eq!(spy.events().await.len(), 2);

    // 500 INTERNAL_ERROR sanitized & 0 events on DB write failure
    let failing_repo = Arc::new(InMemoryTransactionRepo::failing_on_write(
        vec![(fx.family_id, bank.clone())],
        cat_repo.shared_store(),
        "secret dsql connection string",
    ));
    failing_repo
        .seed_transactions(vec![active_tx.clone()])
        .await;
    let spy_fail = Arc::new(SpyPublisher::new());
    let fail_app = test_app(
        cat_repo,
        failing_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy_fail),
    );
    let req = post_req(
        &format!("/transactions/{}/amend", active_tx.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(bank.account_id, exp_cat.id(), "33.00").to_string(),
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
    assert!(!problem["detail"].as_str().unwrap().contains("secret"));
    assert!(spy_fail.events().await.is_empty());
}

#[tokio::test]
async fn post_amend_role_matrix_all_seven_actors_and_auth_guards() {
    let fx = RoleMatrixFixture::new();
    let owner_acc = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let child_acc = seed_account_access(&fx.child, AccountKind::Cash, "USD", false).unwrap();
    let guest_own_acc =
        seed_account_access(&fx.guest_record_own, AccountKind::Cash, "USD", false).unwrap();
    let exp_cat = seed_system_category("Snacks", CategoryKind::Expense).unwrap();

    let tx_for_owner = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.child.member_id,
        child_acc.account_id,
        exp_cat.id(),
        dec!(10),
        "USD",
        ts(2026, 11, 28, 10, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_for_member = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(20),
        "USD",
        ts(2026, 11, 28, 11, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_for_guest_any = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(30),
        "USD",
        ts(2026, 11, 28, 12, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_child_own = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.child.member_id,
        child_acc.account_id,
        exp_cat.id(),
        dec!(5),
        "USD",
        ts(2026, 11, 28, 13, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_guest_own = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.guest_record_own.member_id,
        guest_own_acc.account_id,
        exp_cat.id(),
        dec!(8),
        "USD",
        ts(2026, 11, 28, 14, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_other_for_denied = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(40),
        "USD",
        ts(2026, 11, 28, 15, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, owner_acc.clone()),
            (fx.family_id, child_acc.clone()),
            (fx.family_id, guest_own_acc.clone()),
        ],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![
            tx_for_owner.clone(),
            tx_for_member.clone(),
            tx_for_guest_any.clone(),
            tx_child_own.clone(),
            tx_guest_own.clone(),
            tx_other_for_denied.clone(),
        ])
        .await;
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    // Owner, Member, Guest([RecordAnyTransaction]) can amend ANY member's transaction
    for (actor, target_id, acc_id) in [
        (&fx.owner, tx_for_owner.id(), child_acc.account_id),
        (&fx.member, tx_for_member.id(), owner_acc.account_id),
        (
            &fx.guest_record_any,
            tx_for_guest_any.id(),
            owner_acc.account_id,
        ),
    ] {
        let body = expense_payload(acc_id, exp_cat.id(), "11.00");
        let req = post_req(
            &format!("/transactions/{target_id}/amend"),
            actor.user_id,
            &fx.family_header(),
            &body.to_string(),
        )
        .unwrap();
        assert_eq!(
            send_json(app.clone(), req).await.unwrap().0,
            StatusCode::CREATED
        );
    }

    // Child & Guest([RecordOwnTransactions]) cannot amend another member's tx -> 403
    for actor in [
        &fx.child,
        &fx.guest_record_own,
        &fx.guest_none,
        &fx.guest_view,
    ] {
        let body = expense_payload(owner_acc.account_id, exp_cat.id(), "41.00");
        let req = post_req(
            &format!("/transactions/{}/amend", tx_other_for_denied.id()),
            actor.user_id,
            &fx.family_header(),
            &body.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    // Child cannot amend own tx onto Owner's account -> 403
    let req = post_req(
        &format!("/transactions/{}/amend", tx_child_own.id()),
        fx.child.user_id,
        &fx.family_header(),
        &expense_payload(owner_acc.account_id, exp_cat.id(), "6.00").to_string(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();

    // Child & Guest([RecordOwnTransactions]) CAN amend own tx on own accounts -> 201
    for (actor, target_id, own_acc) in [
        (&fx.child, tx_child_own.id(), child_acc.account_id),
        (
            &fx.guest_record_own,
            tx_guest_own.id(),
            guest_own_acc.account_id,
        ),
    ] {
        let body = expense_payload(own_acc, exp_cat.id(), "6.00");
        let req = post_req(
            &format!("/transactions/{target_id}/amend"),
            actor.user_id,
            &fx.family_header(),
            &body.to_string(),
        )
        .unwrap();
        assert_eq!(
            send_json(app.clone(), req).await.unwrap().0,
            StatusCode::CREATED
        );
    }

    // Auth guards on POST /transactions/{id}/amend
    let body = expense_payload(owner_acc.account_id, exp_cat.id(), "42.00").to_string();
    let uri = format!("/transactions/{}/amend", tx_other_for_denied.id());
    let no_claims = common::request_with_auth(
        axum::http::Method::POST,
        &uri,
        None,
        Some(&fx.family_header()),
        Some(&body),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap();
    let no_family = common::request_with_auth(
        axum::http::Method::POST,
        &uri,
        Some(fx.owner.user_id),
        None,
        Some(&body),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        no_family,
        StatusCode::BAD_REQUEST,
        "MISSING_FAMILY_ID",
    )
    .await
    .unwrap();
    let outsider = post_req(&uri, fx.outsider_user_id, &fx.family_header(), &body).unwrap();
    assert_problem(app, outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY")
        .await
        .unwrap();
    assert_eq!(spy.events().await.len(), 10);
}

#[tokio::test]
async fn delete_transaction_soft_deletes_emits_event_and_enforces_guards_and_rbac() {
    let fx = RoleMatrixFixture::new();
    let owner_acc = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let child_acc = seed_account_access(&fx.child, AccountKind::Cash, "USD", false).unwrap();
    let guest_own_acc =
        seed_account_access(&fx.guest_record_own, AccountKind::Cash, "USD", false).unwrap();
    let exp_cat = seed_system_category("Dining", CategoryKind::Expense).unwrap();

    let tx_to_delete = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(18.00),
        "USD",
        ts(2026, 11, 29, 10, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_to_amend = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(25.00),
        "USD",
        ts(2026, 11, 29, 11, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_member_target = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(12.00),
        "USD",
        ts(2026, 11, 29, 12, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_guest_any_target = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(14.00),
        "USD",
        ts(2026, 11, 29, 13, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_child_own = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.child.member_id,
        child_acc.account_id,
        exp_cat.id(),
        dec!(5.00),
        "USD",
        ts(2026, 11, 29, 14, 0, 0).unwrap(),
    )
    .unwrap();
    let tx_guest_own = seed_expense_tx(
        TransactionId::now_v7(),
        fx.family_id,
        fx.guest_record_own.member_id,
        guest_own_acc.account_id,
        exp_cat.id(),
        dec!(7.00),
        "USD",
        ts(2026, 11, 29, 15, 0, 0).unwrap(),
    )
    .unwrap();
    let other_family_tx = seed_expense_tx(
        TransactionId::now_v7(),
        fx.other_family_id,
        fx.owner.member_id,
        owner_acc.account_id,
        exp_cat.id(),
        dec!(99.00),
        "USD",
        ts(2026, 11, 29, 16, 0, 0).unwrap(),
    )
    .unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![
            (fx.family_id, owner_acc.clone()),
            (fx.family_id, child_acc.clone()),
            (fx.family_id, guest_own_acc.clone()),
        ],
        cat_repo.shared_store(),
    ));
    tx_repo
        .seed_transactions(vec![
            tx_to_delete.clone(),
            tx_to_amend.clone(),
            tx_member_target.clone(),
            tx_guest_any_target.clone(),
            tx_child_own.clone(),
            tx_guest_own.clone(),
            other_family_tx.clone(),
        ])
        .await;
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        Arc::clone(&tx_repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    // 1. Owner deletes tx_to_delete -> 204 No Content, emits TransactionDeleted, hidden from GET
    let req = delete_req(
        &format!("/transactions/{}", tx_to_delete.id()),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    let resp = send(app.clone(), req).await.unwrap();
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    assert!(resp.body.is_empty());
    assert_security_headers(&resp.headers).unwrap();
    assert!(
        tx_repo
            .stored_transaction(tx_to_delete.id())
            .await
            .unwrap()
            .is_deleted()
    );

    let events = spy.events().await;
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        DomainEvent::Ledger(LedgerEvent::TransactionDeleted {
            family_id,
            transaction_id,
            source_account_id,
            destination_account_id,
            deleted_by,
            ..
        }) if *family_id == fx.family_id
            && *transaction_id == tx_to_delete.id()
            && *source_account_id == Some(owner_acc.account_id)
            && destination_account_id.is_none()
            && *deleted_by == fx.owner.member_id
    ));

    // Hidden from GET /transactions (both default and ?include_audit=true)
    for uri in ["/transactions", "/transactions?include_audit=true"] {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(!extract_ids(&body).contains(&tx_to_delete.id().to_string()));
    }

    // 2. Repeat DELETE on already-deleted -> 410 TRANSACTION_DELETED
    let req = delete_req(
        &format!("/transactions/{}", tx_to_delete.id()),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "TRANSACTION_DELETED")
        .await
        .unwrap();

    // 3. Amend tx_to_amend -> DELETE original yields 409 TRANSACTION_ALREADY_AMENDED,
    //    DELETE reversal yields 422 CANNOT_AMEND_REVERSAL
    let req = post_req(
        &format!("/transactions/{}/amend", tx_to_amend.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &expense_payload(owner_acc.account_id, exp_cat.id(), "26.00").to_string(),
    )
    .unwrap();
    let (status, _, amended) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    let reversal_id = amended["reversal"]["id"].as_str().unwrap();

    let req = delete_req(
        &format!("/transactions/{}", tx_to_amend.id()),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::CONFLICT,
        "TRANSACTION_ALREADY_AMENDED",
    )
    .await
    .unwrap();

    let req = delete_req(
        &format!("/transactions/{reversal_id}"),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CANNOT_AMEND_REVERSAL",
    )
    .await
    .unwrap();

    // 4. Invalid UUID or wrong version (v4 instead of v7) -> 400 INVALID_TRANSACTION_ID;
    //    missing/other-family -> 404 TRANSACTION_NOT_FOUND
    for invalid in ["not-a-uuid".to_owned(), Uuid::new_v4().to_string()] {
        let req = delete_req(
            &format!("/transactions/{invalid}"),
            fx.owner.user_id,
            &fx.family_header(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::BAD_REQUEST,
            "INVALID_TRANSACTION_ID",
        )
        .await
        .unwrap();
    }
    for missing in [TransactionId::now_v7(), other_family_tx.id()] {
        let req = delete_req(
            &format!("/transactions/{missing}"),
            fx.owner.user_id,
            &fx.family_header(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::NOT_FOUND,
            "TRANSACTION_NOT_FOUND",
        )
        .await
        .unwrap();
    }

    // 5. 7-actor RBAC matrix: unauthorized callers get 403 INSUFFICIENT_ROLE
    for denied in [
        &fx.child,
        &fx.guest_record_own,
        &fx.guest_none,
        &fx.guest_view,
    ] {
        let req = delete_req(
            &format!("/transactions/{}", tx_member_target.id()),
            denied.user_id,
            &fx.family_header(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    // Member, Guest([RecordAnyTransaction]) delete any tx; Child & Guest([RecordOwn]) delete own tx
    for (actor, target_id) in [
        (&fx.member, tx_member_target.id()),
        (&fx.guest_record_any, tx_guest_any_target.id()),
        (&fx.child, tx_child_own.id()),
        (&fx.guest_record_own, tx_guest_own.id()),
    ] {
        let req = delete_req(
            &format!("/transactions/{target_id}"),
            actor.user_id,
            &fx.family_header(),
        )
        .unwrap();
        assert_eq!(
            send(app.clone(), req).await.unwrap().status,
            StatusCode::NO_CONTENT
        );
    }

    // 6. Auth guards on DELETE /transactions/{id}
    let uri = format!("/transactions/{}", tx_to_delete.id());
    let no_claims = common::request_with_auth(
        axum::http::Method::DELETE,
        &uri,
        None,
        Some(&fx.family_header()),
        None,
    )
    .unwrap();
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap();
    let no_family = common::request_with_auth(
        axum::http::Method::DELETE,
        &uri,
        Some(fx.owner.user_id),
        None,
        None,
    )
    .unwrap();
    assert_problem(
        app.clone(),
        no_family,
        StatusCode::BAD_REQUEST,
        "MISSING_FAMILY_ID",
    )
    .await
    .unwrap();
    let outsider = delete_req(&uri, fx.outsider_user_id, &fx.family_header()).unwrap();
    assert_problem(app, outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY")
        .await
        .unwrap();

    // Events emitted: 1 (owner delete) + 2 (amend) + 4 (RBAC deletes) = 7
    assert_eq!(spy.events().await.len(), 7);
}

// ─── Transactions: caller capabilities on GET, LD-21 & LD-27 on mutations ────

/// Rows seeded for the capability tests; every row is in `fx.family_id`, currency `USD`.
struct CapabilityFixture {
    fx: RoleMatrixFixture,
    owner_acc: domain::ledger::AccountAccess,
    child_acc: domain::ledger::AccountAccess,
    exp_cat: domain::ledger::Category,
    owner_tx: Transaction,
    amended_original: Transaction,
    reversal: Transaction,
    loan_payment: Transaction,
    child_own: Transaction,
    child_on_deleted_own: Transaction,
    child_on_parent_acc: Transaction,
    tx_repo: Arc<InMemoryTransactionRepo>,
    app: axum::Router,
}

impl CapabilityFixture {
    async fn new() -> Result<Self> {
        let fx = RoleMatrixFixture::new();
        let owner_acc = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false)?;
        let child_acc = seed_account_access(&fx.child, AccountKind::Cash, "USD", false)?;
        let child_deleted_acc = seed_account_access(&fx.child, AccountKind::Cash, "USD", true)?;
        let exp_cat = seed_system_category("Snacks", CategoryKind::Expense)?;
        let (fid, cat_id) = (fx.family_id, exp_cat.id());
        let at = |hour| ts(2026, 11, 30, hour, 0, 0);

        let owner_tx = seed_expense_tx(
            TransactionId::now_v7(),
            fid,
            fx.owner.member_id,
            owner_acc.account_id,
            cat_id,
            dec!(10),
            "USD",
            at(8)?,
        )?;
        let amended_original = seed_expense_tx(
            TransactionId::now_v7(),
            fid,
            fx.owner.member_id,
            owner_acc.account_id,
            cat_id,
            dec!(11),
            "USD",
            at(9)?,
        )?;
        let reversal = seed_row(
            fid,
            fx.owner.member_id,
            TransactionKind::Reversal,
            (None, Some(owner_acc.account_id)),
            Some(amended_original.id()),
            at(9)?,
        )?;
        let loan_payment = seed_row(
            fid,
            fx.owner.member_id,
            TransactionKind::LoanPayment,
            (Some(owner_acc.account_id), None),
            None,
            at(10)?,
        )?;
        let child_own = seed_expense_tx(
            TransactionId::now_v7(),
            fid,
            fx.child.member_id,
            child_acc.account_id,
            cat_id,
            dec!(3),
            "USD",
            at(11)?,
        )?;
        let child_on_deleted_own = seed_expense_tx(
            TransactionId::now_v7(),
            fid,
            fx.child.member_id,
            child_deleted_acc.account_id,
            cat_id,
            dec!(4),
            "USD",
            at(12)?,
        )?;
        let child_on_parent_acc = seed_expense_tx(
            TransactionId::now_v7(),
            fid,
            fx.child.member_id,
            owner_acc.account_id,
            cat_id,
            dec!(5),
            "USD",
            at(13)?,
        )?;

        let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![exp_cat.clone()]));
        let tx_repo = Arc::new(InMemoryTransactionRepo::new(
            vec![
                (fid, owner_acc.clone()),
                (fid, child_acc.clone()),
                (fid, child_deleted_acc),
            ],
            cat_repo.shared_store(),
        ));
        tx_repo
            .seed_transactions(vec![
                owner_tx.clone(),
                amended_original.clone(),
                reversal.clone(),
                loan_payment.clone(),
                child_own.clone(),
                child_on_deleted_own.clone(),
                child_on_parent_acc.clone(),
            ])
            .await;
        let app = test_app(
            cat_repo,
            Arc::clone(&tx_repo),
            Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
            Arc::new(SpyPublisher::new()),
        );
        Ok(Self {
            fx,
            owner_acc,
            child_acc,
            exp_cat,
            owner_tx,
            amended_original,
            reversal,
            loan_payment,
            child_own,
            child_on_deleted_own,
            child_on_parent_acc,
            tx_repo,
            app,
        })
    }

    async fn list_as(&self, actor: &TestActor, uri: &str) -> Result<Value> {
        let req = get_req(uri, Some(actor.user_id), Some(&self.fx.family_header()))?;
        let (status, _, body) = send_json(self.app.clone(), req).await?;
        anyhow::ensure!(status == StatusCode::OK, "GET {uri} returned {status}");
        Ok(body)
    }
}

#[tokio::test]
async fn get_transactions_items_carry_caller_specific_capability_flags() {
    let cf = CapabilityFixture::new().await.unwrap();

    // Owner (RecordAnyTransaction) with the audit view: only the guards on the row itself apply.
    let body = cf
        .list_as(&cf.fx.owner, "/transactions?include_audit=true")
        .await
        .unwrap();
    let item = item_by_id(&body, cf.owner_tx.id()).unwrap();
    assert!(
        item.get("id").is_some() && item.get("amount").is_some(),
        "flattened TransactionResponse"
    );
    for (tx, expected) in [
        (&cf.owner_tx, (false, true, true)),
        (&cf.child_on_parent_acc, (false, true, true)),
        (&cf.amended_original, (true, false, false)),
        (&cf.reversal, (false, false, false)),
        (&cf.loan_payment, (false, false, false)),
    ] {
        assert_flags(&body, tx.id(), expected).unwrap();
    }

    // Child (RecordOwnTransactions): own rows on own accounts, deleted own account included (LD-21).
    let body = cf.list_as(&cf.fx.child, "/transactions").await.unwrap();
    assert_flags(&body, cf.child_own.id(), (false, true, true)).unwrap();
    assert_flags(&body, cf.child_on_deleted_own.id(), (false, true, true)).unwrap();
    assert_flags(&body, cf.child_on_parent_acc.id(), (false, false, false)).unwrap();

    // Guest([ViewAllTransactions]) sees rows but may not mutate any of them.
    let body = cf
        .list_as(&cf.fx.guest_view, "/transactions?include_audit=true")
        .await
        .unwrap();
    for tx in [&cf.owner_tx, &cf.child_own, &cf.loan_payment] {
        assert_flags(&body, tx.id(), (false, false, false)).unwrap();
    }
    assert_flags(&body, cf.amended_original.id(), (true, false, false)).unwrap();
}

#[tokio::test]
async fn mutations_enforce_ld21_own_accounts_and_ld27_loan_payment_guard() {
    let cf = CapabilityFixture::new().await.unwrap();
    let family = cf.fx.family_header();

    // LD-21: Child recorded the row but it touches the owner's account -> 403 on amend and delete.
    let uri = format!("/transactions/{}", cf.child_on_parent_acc.id());
    let req = delete_req(&uri, cf.fx.child.user_id, &family).unwrap();
    assert_problem(
        cf.app.clone(),
        req,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await
    .unwrap();
    let payload = expense_payload(cf.child_acc.account_id, cf.exp_cat.id(), "6.00").to_string();
    let req = post_req(
        &format!("{uri}/amend"),
        cf.fx.child.user_id,
        &family,
        &payload,
    )
    .unwrap();
    assert_problem(
        cf.app.clone(),
        req,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await
    .unwrap();
    assert!(
        !cf.tx_repo
            .stored_transaction(cf.child_on_parent_acc.id())
            .await
            .unwrap()
            .is_deleted()
    );

    // LD-21: a soft-deleted own account still counts as owned.
    let uri = format!("/transactions/{}", cf.child_on_deleted_own.id());
    let req = delete_req(&uri, cf.fx.child.user_id, &family).unwrap();
    assert_eq!(
        send(cf.app.clone(), req).await.unwrap().status,
        StatusCode::NO_CONTENT
    );

    // LD-27: even the Owner cannot amend or delete a LoanPayment row here.
    let uri = format!("/transactions/{}", cf.loan_payment.id());
    let req = delete_req(&uri, cf.fx.owner.user_id, &family).unwrap();
    assert_problem(
        cf.app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CANNOT_MUTATE_LOAN_PAYMENT",
    )
    .await
    .unwrap();
    let payload = expense_payload(cf.owner_acc.account_id, cf.exp_cat.id(), "12.00").to_string();
    let req = post_req(
        &format!("{uri}/amend"),
        cf.fx.owner.user_id,
        &family,
        &payload,
    )
    .unwrap();
    assert_problem(
        cf.app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CANNOT_MUTATE_LOAN_PAYMENT",
    )
    .await
    .unwrap();
    assert!(
        !cf.tx_repo
            .stored_transaction(cf.loan_payment.id())
            .await
            .unwrap()
            .is_deleted()
    );
}

fn item_by_id(body: &Value, id: TransactionId) -> Result<&Value> {
    let wanted = id.to_string();
    body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["id"].as_str() == Some(wanted.as_str()))
        .ok_or_else(|| anyhow::anyhow!("transaction {wanted} not in listing"))
}

/// Asserts `(is_amended, can_amend, can_delete)` of one listed row.
fn assert_flags(body: &Value, id: TransactionId, expected: (bool, bool, bool)) -> Result<()> {
    let item = item_by_id(body, id)?;
    let actual = (
        item["is_amended"].as_bool(),
        item["can_amend"].as_bool(),
        item["can_delete"].as_bool(),
    );
    let (is_amended, can_amend, can_delete) = expected;
    anyhow::ensure!(
        actual == (Some(is_amended), Some(can_amend), Some(can_delete)),
        "row {id}: expected (is_amended, can_amend, can_delete) = {expected:?}, got {actual:?}"
    );
    Ok(())
}

/// Seeds a category-less row of any kind; `accounts` is `(source, destination)`.
fn seed_row(
    family_id: FamilyId,
    recorded_by: MemberId,
    kind: TransactionKind,
    accounts: (Option<AccountId>, Option<AccountId>),
    amendment_of_id: Option<TransactionId>,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    Ok(Transaction::reconstitute(TransactionParams {
        id: TransactionId::now_v7(),
        family_id,
        recorded_by,
        kind,
        amount: PositiveMoney::new(dec!(11), CurrencyCode::try_new("USD")?)?,
        destination_amount: None,
        source_account_id: accounts.0,
        destination_account_id: accounts.1,
        category_id: None,
        amendment_of_id,
        tags: vec![],
        description: None,
        occurred_at,
        created_at: occurred_at,
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    }))
}

fn assert_fx_spread(
    value: &Value,
    expected_amount: Decimal,
    expected_currency: &str,
) -> Result<()> {
    let spread: SignedMoney = serde_json::from_value(value.clone())?;
    anyhow::ensure!(
        spread.amount() == expected_amount,
        "expected fx_spread amount {expected_amount}, got {}",
        spread.amount()
    );
    anyhow::ensure!(
        spread.currency().as_ref() == expected_currency,
        "expected fx_spread currency {expected_currency}, got {}",
        spread.currency()
    );
    Ok(())
}

fn ts(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Result<DateTime<Utc>> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .single()
        .ok_or_else(|| anyhow::anyhow!("invalid test timestamp"))
}

#[allow(clippy::too_many_arguments)]
fn seed_expense_tx(
    id: TransactionId,
    family_id: FamilyId,
    recorded_by: MemberId,
    source_account_id: AccountId,
    category_id: CategoryId,
    amount: Decimal,
    currency: &str,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    let money = PositiveMoney::new(amount, CurrencyCode::try_new(currency)?)?;
    Ok(Transaction::reconstitute(TransactionParams {
        id,
        family_id,
        recorded_by,
        kind: TransactionKind::Expense,
        amount: money,
        destination_amount: None,
        source_account_id: Some(source_account_id),
        destination_account_id: None,
        category_id: Some(category_id),
        amendment_of_id: None,
        tags: vec![],
        description: None,
        occurred_at,
        created_at: occurred_at,
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    }))
}

#[allow(clippy::too_many_arguments)]
fn seed_transfer_tx(
    id: TransactionId,
    family_id: FamilyId,
    recorded_by: MemberId,
    source_account_id: AccountId,
    destination_account_id: AccountId,
    amount: Decimal,
    currency: &str,
    destination_amount: Option<(Decimal, &str)>,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    let money = PositiveMoney::new(amount, CurrencyCode::try_new(currency)?)?;
    let dest_money = destination_amount
        .map(|(amt, cur)| PositiveMoney::new(amt, CurrencyCode::try_new(cur)?))
        .transpose()?;
    Ok(Transaction::reconstitute(TransactionParams {
        id,
        family_id,
        recorded_by,
        kind: TransactionKind::Transfer,
        amount: money,
        destination_amount: dest_money,
        source_account_id: Some(source_account_id),
        destination_account_id: Some(destination_account_id),
        category_id: None,
        amendment_of_id: None,
        tags: vec![],
        description: None,
        occurred_at,
        created_at: occurred_at,
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    }))
}

fn expense_payload(account_id: AccountId, category_id: CategoryId, amount: &str) -> Value {
    json!({
        "kind": "expense",
        "amount": {"amount": amount, "currency": "USD"},
        "source_account_id": account_id,
        "category_id": category_id,
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": Uuid::new_v4()
    })
}

fn extract_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["id"].as_str().map(ToOwned::to_owned))
        .collect()
}

// ─── LD-30: POST /transactions rejects kind = "loan_payment" ─────────────────

#[tokio::test]
async fn ld_30_post_transactions_rejects_loan_payment_even_for_owner() {
    let fx = RoleMatrixFixture::new();
    let bank = seed_account_access(&fx.owner, AccountKind::BankAccount, "EUR", false).unwrap();
    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![(fx.family_id, bank.clone())],
        cat_repo.shared_store(),
    ));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        Arc::clone(&tx_repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let body = json!({
        "kind": "loan_payment",
        "amount": { "amount": "250.00", "currency": "EUR" },
        "source_account_id": bank.account_id,
        "occurred_at": "2026-12-10T12:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req(
        "/transactions",
        fx.owner.user_id,
        &fx.family_header(),
        &body.to_string(),
    )
    .unwrap();
    assert_problem(
        app,
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVARIANT_VIOLATION",
    )
    .await
    .unwrap();
    assert!(spy.events().await.is_empty());
}
