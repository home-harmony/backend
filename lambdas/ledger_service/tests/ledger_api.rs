//! Layer 2b Axum `oneshot()` integration tests for `ledger_service` (Slice B2).

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    InMemoryCategoryRepo, InMemoryMembershipReader, InMemoryTransactionRepo, RoleMatrixFixture,
    TestActor, assert_problem, assert_security_headers, delete_req, get_req, post_req, put_req,
    seed_account_access, seed_custom_category, seed_system_category, send, send_json,
    soft_delete_category_seed, test_app,
};
use domain::{
    events::DomainEvent,
    value_objects::{AccountId, AccountKind, CategoryId, CategoryKind, TransactionId, TransactionKind},
};
use infrastructure::events::SpyPublisher;

// ─── Categories: RBAC Matrix, Filtering & CRUD ───────────────────────────────

#[tokio::test]
async fn get_categories_role_matrix_all_seven_actors() {
    let fx = RoleMatrixFixture::new();
    let sys_inc = seed_system_category("Salary", CategoryKind::Income).unwrap();
    let custom_exp = seed_custom_category(fx.family_id, &fx.owner, "Pets", CategoryKind::Expense).unwrap();
    let other_exp = seed_custom_category(fx.other_family_id, &fx.owner, "OtherFam", CategoryKind::Expense).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        sys_inc, custom_exp, other_exp,
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(vec![], cat_repo.shared_store()));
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
        let req = get_req("/categories", Some(actor.user_id), Some(&fx.family_header())).unwrap();
        let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers).unwrap();
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
    }

    let req = get_req("/categories", Some(fx.guest_none.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
}

#[tokio::test]
async fn get_categories_filters_by_kind_and_include_deleted_and_rejects_bad_query() {
    let fx = RoleMatrixFixture::new();
    let sys_inc = seed_system_category("Salary", CategoryKind::Income).unwrap();
    let sys_trf = seed_system_category("Transfer", CategoryKind::Transfer).unwrap();
    let custom_exp = seed_custom_category(fx.family_id, &fx.owner, "Dining", CategoryKind::Expense).unwrap();
    let mut deleted_exp = seed_custom_category(fx.family_id, &fx.owner, "OldExp", CategoryKind::Expense).unwrap();
    soft_delete_category_seed(&mut deleted_exp, &fx.owner).unwrap();

    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        sys_inc.clone(),
        sys_trf.clone(),
        custom_exp.clone(),
        deleted_exp.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(vec![], cat_repo.shared_store()));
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
        assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_QUERY_PARAM")
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn category_mutations_role_matrix_all_seven_actors() {
    let fx = RoleMatrixFixture::new();
    let custom_a = seed_custom_category(fx.family_id, &fx.owner, "Cat A", CategoryKind::Expense).unwrap();
    let custom_b = seed_custom_category(fx.family_id, &fx.owner, "Cat B", CategoryKind::Expense).unwrap();
    let custom_c = seed_custom_category(fx.family_id, &fx.owner, "Cat C", CategoryKind::Expense).unwrap();
    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        custom_a.clone(),
        custom_b.clone(),
        custom_c.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(vec![], cat_repo.shared_store()));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let allowed = [&fx.owner, &fx.member, &fx.guest_record_any];
    let denied = [&fx.child, &fx.guest_none, &fx.guest_view, &fx.guest_record_own];

    for actor in allowed {
        let create_body = json!({"name": "Created", "kind": "expense"}).to_string();
        let req = post_req("/categories", actor.user_id, &fx.family_header(), &create_body).unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);

        let put_body = json!({"name": "Renamed"}).to_string();
        let req = put_req(&format!("/categories/{}", custom_a.id()), actor.user_id, &fx.family_header(), &put_body).unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }

    for actor in denied {
        let create_body = json!({"name": "Denied", "kind": "expense"}).to_string();
        let req = post_req("/categories", actor.user_id, &fx.family_header(), &create_body).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await.unwrap();

        let put_body = json!({"name": "Denied"}).to_string();
        let req = put_req(&format!("/categories/{}", custom_a.id()), actor.user_id, &fx.family_header(), &put_body).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await.unwrap();

        let req = delete_req(&format!("/categories/{}", custom_a.id()), actor.user_id, &fx.family_header()).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await.unwrap();
    }

    for (actor, target) in [
        (&fx.owner, custom_a.id()),
        (&fx.member, custom_b.id()),
        (&fx.guest_record_any, custom_c.id()),
    ] {
        let req = delete_req(&format!("/categories/{target}"), actor.user_id, &fx.family_header()).unwrap();
        assert_eq!(send(app.clone(), req).await.unwrap().status, StatusCode::NO_CONTENT);
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn custom_category_crud_system_protection_and_error_codes() {
    let fx = RoleMatrixFixture::new();
    let system_cat = seed_system_category("Groceries", CategoryKind::Expense).unwrap();
    let other_cat = seed_custom_category(fx.other_family_id, &fx.owner, "Other", CategoryKind::Income).unwrap();
    let cat_repo = Arc::new(InMemoryCategoryRepo::with_categories(vec![
        system_cat.clone(),
        other_cat.clone(),
    ]));
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(vec![], cat_repo.shared_store()));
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
    let req = post_req("/categories", fx.owner.user_id, &fx.family_header(), &create.to_string()).unwrap();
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
    let req = put_req(&format!("/categories/{created_id}"), fx.member.user_id, &fx.family_header(), &update.to_string()).unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["name"], "Cafes");
    assert_eq!(body["kind"], "expense");
    assert!(body["icon"].is_null());
    assert_eq!(body["color"], "#11AA22");

    // Soft-delete custom category -> 204 No Content
    let req = delete_req(&format!("/categories/{created_id}"), fx.owner.user_id, &fx.family_header()).unwrap();
    let resp = send(app.clone(), req).await.unwrap();
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    assert!(resp.body.is_empty());
    assert_security_headers(&resp.headers).unwrap();
    assert!(cat_repo.stored_category(created_id).await.unwrap().is_deleted());

    // Repeat PUT & DELETE on soft-deleted custom category -> 410 CATEGORY_DELETED
    let req = put_req(&format!("/categories/{created_id}"), fx.owner.user_id, &fx.family_header(), &update.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "CATEGORY_DELETED").await.unwrap();
    let req = delete_req(&format!("/categories/{created_id}"), fx.owner.user_id, &fx.family_header()).unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "CATEGORY_DELETED").await.unwrap();

    // System category is read-only -> 409 CANNOT_MODIFY_SYSTEM_CATEGORY
    let sys_uri = format!("/categories/{}", system_cat.id());
    let req = put_req(&sys_uri, fx.owner.user_id, &fx.family_header(), &update.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::CONFLICT, "CANNOT_MODIFY_SYSTEM_CATEGORY").await.unwrap();
    let req = delete_req(&sys_uri, fx.owner.user_id, &fx.family_header()).unwrap();
    assert_problem(app.clone(), req, StatusCode::CONFLICT, "CANNOT_MODIFY_SYSTEM_CATEGORY").await.unwrap();

    // Invalid UUID -> 400 INVALID_CATEGORY_ID
    let req = put_req("/categories/not-a-uuid", fx.owner.user_id, &fx.family_header(), &update.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_CATEGORY_ID").await.unwrap();
    let req = delete_req("/categories/not-a-uuid", fx.owner.user_id, &fx.family_header()).unwrap();
    assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_CATEGORY_ID").await.unwrap();

    // Missing or other-family category -> 404 CATEGORY_NOT_FOUND
    for missing in [CategoryId::new_v4(), other_cat.id()] {
        let uri = format!("/categories/{missing}");
        let req = put_req(&uri, fx.owner.user_id, &fx.family_header(), &update.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "CATEGORY_NOT_FOUND").await.unwrap();
        let req = delete_req(&uri, fx.owner.user_id, &fx.family_header()).unwrap();
        assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "CATEGORY_NOT_FOUND").await.unwrap();
    }

    // VO validation errors on POST /categories
    for (bad_payload, code) in [
        (json!({"name": "   ", "kind": "expense"}), "INVALID_CATEGORY_NAME"),
        (json!({"name": "Food", "kind": "expense", "icon": ""}), "INVALID_CATEGORY_ICON"),
        (json!({"name": "Food", "kind": "expense", "color": "red"}), "INVALID_HEX_COLOR"),
    ] {
        let req = post_req("/categories", fx.owner.user_id, &fx.family_header(), &bad_payload.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, code).await.unwrap();
    }

    let bad_json = post_req("/categories", fx.owner.user_id, &fx.family_header(), "{broken").unwrap();
    assert_problem(app, bad_json, StatusCode::BAD_REQUEST, "INVALID_JSON").await.unwrap();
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &inc_body.to_string()).unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    let tx_id: TransactionId = body["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(tx_id.as_uuid().get_version_num(), 7);
    assert_eq!(body["kind"], "income");
    assert_eq!(body["recorded_by"], fx.owner.member_id.to_string());
    assert!(body["source_account_id"].is_null());
    assert_eq!(body["destination_account_id"], checking.account_id.to_string());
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
    let req = post_req("/transactions", fx.member.user_id, &fx.family_header(), &exp_body.to_string()).unwrap();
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &trf_body.to_string()).unwrap();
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &cw_body.to_string()).unwrap();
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &fx_trf_body.to_string()).unwrap();
    let (status, _, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["implied_rate"], "0.9");

    let events = spy.events().await;
    assert_eq!(events.len(), 5);
    assert!(matches!(
        &events[0],
        DomainEvent::TransactionRecorded {
            family_id,
            transaction_id,
            kind: TransactionKind::Income,
            ..
        } if *family_id == fx.family_id && *transaction_id == tx_id
    ));
}

#[tokio::test]
async fn post_transactions_role_matrix_all_seven_actors_own_and_other_accounts() {
    let fx = RoleMatrixFixture::new();
    let owner_acc = seed_account_access(&fx.owner, AccountKind::BankAccount, "USD", false).unwrap();
    let child_acc = seed_account_access(&fx.child, AccountKind::Cash, "USD", false).unwrap();
    let child_acc2 = seed_account_access(&fx.child, AccountKind::DebitCard, "USD", false).unwrap();
    let guest_own_acc = seed_account_access(&fx.guest_record_own, AccountKind::Cash, "USD", false).unwrap();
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
        let req = post_req("/transactions", allowed.user_id, &fx.family_header(), &body.to_string()).unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
    }

    // Recording on owner's account: Child, Guest([]), Guest([ViewAll]), Guest([RecordOwn]) denied
    for denied in [&fx.child, &fx.guest_none, &fx.guest_view, &fx.guest_record_own] {
        let body = expense_payload(owner_acc.account_id, exp_cat.id(), "12.00");
        let req = post_req("/transactions", denied.user_id, &fx.family_header(), &body.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await.unwrap();
    }

    // Child & Guest([RecordOwnTransactions]) CAN record on their OWN accounts
    for (actor, own_acc) in [
        (&fx.child, child_acc.account_id),
        (&fx.guest_record_own, guest_own_acc.account_id),
    ] {
        let body = expense_payload(own_acc, exp_cat.id(), "5.00");
        let req = post_req("/transactions", actor.user_id, &fx.family_header(), &body.to_string()).unwrap();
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
    let req = post_req("/transactions", fx.child.user_id, &fx.family_header(), &own_trf.to_string()).unwrap();
    assert_eq!(send_json(app.clone(), req).await.unwrap().0, StatusCode::CREATED);

    let cross_owner_trf = json!({
        "kind": "transfer",
        "amount": {"amount": "10.00", "currency": "USD"},
        "source_account_id": child_acc.account_id,
        "destination_account_id": owner_acc.account_id,
        "occurred_at": "2026-11-30T10:00:00Z",
        "idempotency_key": Uuid::new_v4()
    });
    let req = post_req("/transactions", fx.child.user_id, &fx.family_header(), &cross_owner_trf.to_string()).unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await.unwrap();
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
    let mut deleted_cat = seed_custom_category(fx.family_id, &fx.owner, "Old", CategoryKind::Expense).unwrap();
    soft_delete_category_seed(&mut deleted_cat, &fx.owner).unwrap();
    let other_cat = seed_custom_category(fx.other_family_id, &fx.owner, "Other", CategoryKind::Expense).unwrap();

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
        let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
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
        let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "NON_POSITIVE_AMOUNT")
            .await
            .unwrap();
    }

    // NUMERIC(19,4) magnitude/scale & malformed decimal -> 422 INVARIANT_VIOLATION (amount & destination_amount)
    for amt in ["1000000000000000", "0.00001", "10.12345", "not-a-decimal"] {
        let payload = expense_payload(bank.account_id, exp_cat.id(), amt);
        let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "INVARIANT_VIOLATION")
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
        let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &dest_payload.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "INVARIANT_VIOLATION")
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "TOO_MANY_TAGS")
        .await
        .unwrap();

    // Invalid tag & invalid description
    let bad_tag = json!({
        "kind": "expense", "amount": {"amount": "15.00", "currency": "USD"},
        "source_account_id": bank.account_id, "category_id": exp_cat.id(),
        "tags": ["   "],
        "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
    });
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &bad_tag.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "INVALID_TAG")
        .await
        .unwrap();

    let bad_desc = json!({
        "kind": "expense", "amount": {"amount": "15.00", "currency": "USD"},
        "source_account_id": bank.account_id, "category_id": exp_cat.id(),
        "description": "   ",
        "occurred_at": "2026-11-30T10:00:00Z", "idempotency_key": Uuid::new_v4()
    });
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &bad_desc.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "INVALID_DESCRIPTION")
        .await
        .unwrap();

    let bad_json = post_req("/transactions", fx.owner.user_id, &fx.family_header(), "{invalid").unwrap();
    assert_problem(app, bad_json, StatusCode::BAD_REQUEST, "INVALID_JSON")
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &first_payload.to_string()).unwrap();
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &replay_payload.to_string()).unwrap();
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &conflict_payload.to_string()).unwrap();
    assert_problem(app, req, StatusCode::CONFLICT, "IDEMPOTENCY_CONFLICT")
        .await
        .unwrap();
    assert_eq!(spy.events().await.len(), 1);
    assert_eq!(tx_repo.stored_count().await, 1);
}

#[tokio::test]
async fn post_transactions_repo_failure_500_sanitized_and_best_effort_publish_failure_returns_201() {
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
    let body = assert_problem(app, req, StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR")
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
    let req = post_req("/transactions", fx.owner.user_id, &fx.family_header(), &payload2.to_string()).unwrap();
    let (status, headers, _) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
}

#[tokio::test]
async fn auth_middleware_rejects_missing_claims_headers_and_non_members() {
    let fx = RoleMatrixFixture::new();
    let cat_repo = Arc::new(InMemoryCategoryRepo::default());
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(vec![], cat_repo.shared_store()));
    let app = test_app(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    let no_claims = get_req("/categories", None, Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), no_claims, StatusCode::UNAUTHORIZED, "MISSING_CLAIMS").await.unwrap();

    let no_header = get_req("/categories", Some(fx.owner.user_id), None).unwrap();
    assert_problem(app.clone(), no_header, StatusCode::BAD_REQUEST, "MISSING_FAMILY_ID").await.unwrap();

    let bad_header = get_req("/categories", Some(fx.owner.user_id), Some("not-a-uuid")).unwrap();
    assert_problem(app.clone(), bad_header, StatusCode::BAD_REQUEST, "INVALID_FAMILY_ID").await.unwrap();

    let outsider = get_req("/categories", Some(fx.outsider_user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY").await.unwrap();

    let removed = get_req("/categories", Some(fx.removed_member.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, removed, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY").await.unwrap();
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
