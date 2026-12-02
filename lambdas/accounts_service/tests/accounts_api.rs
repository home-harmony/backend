//! Layer 2b Axum `oneshot()` integration tests for `accounts_service`.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{TimeZone, Utc};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use uuid::Uuid;

use accounts_service::{compute_and_store_account_snapshot, compute_and_store_family_snapshots};
use common::{
    InMemoryAccountRepo, InMemoryBalanceReader, InMemoryMembershipReader, InMemorySnapshotRepo,
    RoleMatrixFixture, TestActor, assert_problem, assert_security_headers, delete_req, get_req,
    post_req, put_req, seed_account, seed_movement, seed_movement_with_lifecycle, seed_snapshot,
    seed_snapshot_with_as_of, send, send_json, soft_delete_seed, test_app, test_app_with_ledger,
};
use domain::{
    errors::DomainError,
    events::DomainEvent,
    value_objects::{AccountId, AccountKind, MemberId, YearMonth},
};
use infrastructure::{db::pagination::PageCursor, events::SpyPublisher};

#[tokio::test]
async fn post_accounts_registers_credit_card_with_negative_balance_and_emits_event() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(Arc::clone(&repo), membership, Arc::clone(&spy));

    let payload = json!({
        "name": "Sapphire Reserve",
        "kind": "credit_card",
        "currency": "USD",
        "opening_balance": "-1250.50",
        "credit_limit": "15000.00",
        "last_four": "9876",
        "bank_name": "Chase",
        "color": "#1a2b3c",
        "included_in_budget": false
    });
    let req = post_req(
        "/accounts",
        fx.member.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();

    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["family_id"], fx.family_id.to_string());
    assert_eq!(body["owner_member_id"], fx.member.member_id.to_string());
    assert_eq!(body["name"], "Sapphire Reserve");
    assert_eq!(body["kind"], "credit_card");
    assert_eq!(body["currency"], "USD");
    assert_eq!(
        body["opening_balance"],
        json!({"amount": "-1250.50", "currency": "USD"})
    );
    assert_eq!(
        body["current_balance"],
        json!({"amount": "-1250.50", "currency": "USD"})
    );
    assert_eq!(
        body["credit_limit"],
        json!({"amount": "15000.00", "currency": "USD"})
    );
    assert_eq!(body["last_four"], "9876");
    assert_eq!(body["bank_name"], "Chase");
    assert_eq!(body["color"], "#1A2B3C");
    assert_eq!(body["included_in_budget"], false);
    assert!(body["created_at"].as_str().is_some());
    assert!(body["deleted_at"].is_null());

    let events = spy.events().await;
    assert_eq!(events.len(), 1);
    let expected_id: AccountId = body["id"].as_str().unwrap().parse().unwrap();
    assert!(matches!(
        &events[0],
        DomainEvent::AccountRegistered {
            family_id,
            account_id,
            owner_member_id,
            kind: AccountKind::CreditCard,
            currency,
            ..
        } if *family_id == fx.family_id
            && *account_id == expected_id
            && *owner_member_id == fx.member.member_id
            && currency.as_str() == "USD"
    ));
}

#[tokio::test]
async fn post_accounts_defaults_opening_balance_to_zero_and_included_in_budget_to_true() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, membership, spy);

    let payload = json!({ "name": "Cash Wallet", "kind": "cash", "currency": "EUR" });
    let req = post_req(
        "/accounts",
        fx.child.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();

    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(
        body["opening_balance"],
        json!({"amount": "0", "currency": "EUR"})
    );
    assert_eq!(
        body["current_balance"],
        json!({"amount": "0", "currency": "EUR"})
    );
    assert_eq!(body["included_in_budget"], true);
    assert!(body["credit_limit"].is_null());
    assert!(body["last_four"].is_null());
    assert!(body["bank_name"].is_null());
    assert!(body["color"].is_null());
}

#[tokio::test]
async fn post_accounts_rejects_credit_limit_on_non_credit_card_kinds() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, membership, Arc::clone(&spy));

    for kind in ["debit_card", "cash", "bank_account"] {
        let payload = json!({
            "name": "Checking",
            "kind": kind,
            "currency": "USD",
            "credit_limit": "500.00"
        });
        let req = post_req(
            "/accounts",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            "CREDIT_LIMIT_NOT_ALLOWED",
        )
        .await
        .unwrap();
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_accounts_owner_assigns_to_active_member_and_rejects_inactive_or_unknown() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, membership, Arc::clone(&spy));

    let valid = json!({
        "name": "Child Allowance",
        "kind": "cash",
        "currency": "USD",
        "owner_member_id": fx.child.member_id
    });
    let req = post_req(
        "/accounts",
        fx.owner.user_id,
        &fx.family_header(),
        &valid.to_string(),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["owner_member_id"], fx.child.member_id.to_string());
    assert_eq!(spy.events().await.len(), 1);

    for invalid_target in [fx.removed_member.member_id, MemberId::new_v4()] {
        let payload = json!({
            "name": "Orphan Account",
            "kind": "cash",
            "currency": "USD",
            "owner_member_id": invalid_target
        });
        let req = post_req(
            "/accounts",
            fx.owner.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "MEMBER_NOT_FOUND")
            .await
            .unwrap();
    }
    assert_eq!(spy.events().await.len(), 1);
}

#[tokio::test]
async fn post_accounts_non_owner_cannot_assign_to_another_member() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, membership, Arc::clone(&spy));

    for actor in [&fx.member, &fx.child, &fx.guest_manage, &fx.guest_both] {
        let payload = json!({
            "name": "Assigned Account",
            "kind": "cash",
            "currency": "USD",
            "owner_member_id": fx.owner.member_id
        });
        let req = post_req(
            "/accounts",
            actor.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_accounts_enforces_numeric_19_4_bounds_and_validation_errors() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, membership, Arc::clone(&spy));

    let bad_decimals = [
        json!({"name": "A", "kind": "cash", "currency": "USD", "opening_balance": "1000000000000000"}),
        json!({"name": "A", "kind": "cash", "currency": "USD", "opening_balance": "-1000000000000000"}),
        json!({"name": "A", "kind": "cash", "currency": "USD", "opening_balance": "0.00001"}),
        json!({"name": "A", "kind": "cash", "currency": "USD", "opening_balance": "not-a-number"}),
        json!({"name": "A", "kind": "credit_card", "currency": "USD", "credit_limit": "9999999999999999.00"}),
        json!({"name": "A", "kind": "credit_card", "currency": "USD", "credit_limit": "10.12345"}),
    ];
    for payload in bad_decimals {
        let req = post_req(
            "/accounts",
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
    }

    let neg_limit =
        json!({"name": "CC", "kind": "credit_card", "currency": "USD", "credit_limit": "-1.00"});
    let req = post_req(
        "/accounts",
        fx.owner.user_id,
        &fx.family_header(),
        &neg_limit.to_string(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "NEGATIVE_AMOUNT",
    )
    .await
    .unwrap();

    let bad_json = post_req(
        "/accounts",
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

    let vo_cases = [
        (
            json!({"name": "   ", "kind": "cash", "currency": "USD"}),
            "INVALID_ACCOUNT_NAME",
        ),
        (
            json!({"name": "Cash", "kind": "cash", "currency": "usd"}),
            "INVALID_CURRENCY_CODE",
        ),
        (
            json!({"name": "Cash", "kind": "cash", "currency": "US"}),
            "INVALID_CURRENCY_CODE",
        ),
        (
            json!({"name": "Cash", "kind": "cash", "currency": "USD", "bank_name": ""}),
            "INVALID_BANK_NAME",
        ),
        (
            json!({"name": "Cash", "kind": "cash", "currency": "USD", "last_four": "12ab"}),
            "INVALID_LAST_FOUR",
        ),
        (
            json!({"name": "Cash", "kind": "cash", "currency": "USD", "color": "blue"}),
            "INVALID_HEX_COLOR",
        ),
    ];
    for (payload, expected_code) in vo_cases {
        let req = post_req(
            "/accounts",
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
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_accounts_zero_events_on_repo_failure_and_best_effort_publish_failure_returns_201() {
    let fx = RoleMatrixFixture::new();
    let failing_repo = Arc::new(InMemoryAccountRepo::failing_on_write(
        vec![],
        "secret db conn error",
    ));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(failing_repo, Arc::clone(&membership), Arc::clone(&spy));

    let payload = json!({"name": "Primary", "kind": "bank_account", "currency": "USD"});
    let req = post_req(
        "/accounts",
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
    assert!(
        !body["detail"]
            .as_str()
            .unwrap()
            .contains("secret db conn error")
    );
    assert!(spy.events().await.is_empty());

    let ok_repo = Arc::new(InMemoryAccountRepo::default());
    let failing_spy = Arc::new(SpyPublisher::failing("eventbridge unavailable"));
    let app = test_app(ok_repo, membership, failing_spy);
    let req = post_req(
        "/accounts",
        fx.owner.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, headers, _) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
}

#[tokio::test]
async fn post_accounts_role_matrix_all_seven_actors() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, membership, Arc::clone(&spy));

    let allowed: [&TestActor; 5] = [
        &fx.owner,
        &fx.member,
        &fx.child,
        &fx.guest_manage,
        &fx.guest_both,
    ];
    for actor in allowed {
        let payload = json!({"name": "My Account", "kind": "cash", "currency": "USD"});
        let req = post_req(
            "/accounts",
            actor.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["owner_member_id"], actor.member_id.to_string());
    }
    for denied in [&fx.guest_none, &fx.guest_view] {
        let payload = json!({"name": "Denied", "kind": "cash", "currency": "USD"});
        let req = post_req(
            "/accounts",
            denied.user_id,
            &fx.family_header(),
            &payload.to_string(),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }
    assert_eq!(spy.events().await.len(), 5);
}

#[tokio::test]
async fn get_accounts_respects_include_deleted_and_rejects_malformed_query() {
    let fx = RoleMatrixFixture::new();
    let active = seed_account(
        fx.family_id,
        &fx.owner,
        "Active",
        AccountKind::BankAccount,
        "USD",
        dec!(500.00),
        None,
    )
    .unwrap();
    let mut deleted = seed_account(
        fx.family_id,
        &fx.owner,
        "Closed",
        AccountKind::Cash,
        "USD",
        dec!(0.00),
        None,
    )
    .unwrap();
    soft_delete_seed(&mut deleted, &fx.owner).unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        active.clone(),
        deleted.clone(),
    ]));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let app = test_app(repo, membership, Arc::new(SpyPublisher::new()));

    for uri in ["/accounts", "/accounts?include_deleted=false"] {
        let req = get_req(uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers).unwrap();
        let items = body["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], active.id().to_string());
    }

    let req = get_req(
        "/accounts?include_deleted=true",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let closed_item = items
        .iter()
        .find(|i| i["id"] == deleted.id().to_string())
        .unwrap();
    assert!(closed_item["deleted_at"].as_str().is_some());

    for bad_uri in [
        "/accounts?include_deleted=maybe",
        "/accounts?include_deleted=1",
        "/accounts?include_deleted=",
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
async fn get_accounts_role_matrix_filters_visibility_and_enforces_tenant_isolation() {
    let fx = RoleMatrixFixture::new();
    let owner_acc = seed_account(
        fx.family_id,
        &fx.owner,
        "Owner",
        AccountKind::BankAccount,
        "USD",
        dec!(100),
        None,
    )
    .unwrap();
    let child_acc = seed_account(
        fx.family_id,
        &fx.child,
        "Child",
        AccountKind::Cash,
        "USD",
        dec!(20),
        None,
    )
    .unwrap();
    let guest_acc = seed_account(
        fx.family_id,
        &fx.guest_manage,
        "GuestOwn",
        AccountKind::Cash,
        "USD",
        dec!(30),
        None,
    )
    .unwrap();
    let other_fam_acc = seed_account(
        fx.other_family_id,
        &fx.owner,
        "OtherFam",
        AccountKind::Cash,
        "USD",
        dec!(999),
        None,
    )
    .unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        owner_acc,
        child_acc.clone(),
        guest_acc.clone(),
        other_fam_acc,
    ]));
    let app = test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    for viewer in [&fx.owner, &fx.member, &fx.guest_view, &fx.guest_both] {
        let req = get_req("/accounts", Some(viewer.user_id), Some(&fx.family_header())).unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["items"].as_array().unwrap().len(), 3);
    }

    let req = get_req(
        "/accounts",
        Some(fx.child.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![child_acc.id().to_string()]);

    let req = get_req(
        "/accounts",
        Some(fx.guest_manage.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![guest_acc.id().to_string()]);

    let req = get_req(
        "/accounts",
        Some(fx.guest_none.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
}

#[tokio::test]
async fn get_account_by_id_returns_200_400_403_404_410_and_role_matrix() {
    let fx = RoleMatrixFixture::new();
    let member_acc = seed_account(
        fx.family_id,
        &fx.member,
        "Member Card",
        AccountKind::DebitCard,
        "USD",
        dec!(75.25),
        None,
    )
    .unwrap();
    let mut deleted_acc = seed_account(
        fx.family_id,
        &fx.member,
        "Old Card",
        AccountKind::Cash,
        "USD",
        dec!(0),
        None,
    )
    .unwrap();
    soft_delete_seed(&mut deleted_acc, &fx.member).unwrap();
    let other_fam_acc = seed_account(
        fx.other_family_id,
        &fx.owner,
        "Other",
        AccountKind::Cash,
        "USD",
        dec!(10),
        None,
    )
    .unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        member_acc.clone(),
        deleted_acc.clone(),
        other_fam_acc.clone(),
    ]));
    let app = test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );
    let uri = format!("/accounts/{}", member_acc.id());

    for allowed in [&fx.owner, &fx.member, &fx.guest_view, &fx.guest_both] {
        let req = get_req(&uri, Some(allowed.user_id), Some(&fx.family_header())).unwrap();
        let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers).unwrap();
        assert_eq!(body["id"], member_acc.id().to_string());
    }
    for denied in [&fx.child, &fx.guest_manage, &fx.guest_none] {
        let req = get_req(&uri, Some(denied.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    let invalid = get_req(
        "/accounts/not-a-uuid",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        invalid,
        StatusCode::BAD_REQUEST,
        "INVALID_ACCOUNT_ID",
    )
    .await
    .unwrap();

    for missing_id in [AccountId::new_v4(), other_fam_acc.id()] {
        let req = get_req(
            &format!("/accounts/{missing_id}"),
            Some(fx.owner.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND")
            .await
            .unwrap();
    }

    let del_uri = format!("/accounts/{}", deleted_acc.id());
    let req = get_req(&del_uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "ACCOUNT_DELETED")
        .await
        .unwrap();

    let req = get_req(&del_uri, Some(fx.child.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
}

#[tokio::test]
async fn put_account_updates_mutable_fields_preserves_immutable_and_emits_zero_events() {
    let fx = RoleMatrixFixture::new();
    let card = seed_account(
        fx.family_id,
        &fx.member,
        "Original Card",
        AccountKind::CreditCard,
        "USD",
        dec!(-250.00),
        Some(dec!(5000.00)),
    )
    .unwrap();
    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![card.clone()]));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        Arc::clone(&repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );

    let payload = json!({
        "name": "Renamed Card",
        "credit_limit": "7500.50",
        "last_four": null,
        "bank_name": "Updated Bank",
        "color": "#ff00aa",
        "included_in_budget": false
    });
    let uri = format!("/accounts/{}", card.id());
    let req = put_req(
        &uri,
        fx.member.user_id,
        &fx.family_header(),
        &payload.to_string(),
    )
    .unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["id"], card.id().to_string());
    assert_eq!(body["family_id"], fx.family_id.to_string());
    assert_eq!(body["owner_member_id"], fx.member.member_id.to_string());
    assert_eq!(body["kind"], "credit_card");
    assert_eq!(body["currency"], "USD");
    assert_eq!(
        body["opening_balance"],
        json!({"amount": "-250.00", "currency": "USD"})
    );
    assert_eq!(body["name"], "Renamed Card");
    assert_eq!(
        body["credit_limit"],
        json!({"amount": "7500.50", "currency": "USD"})
    );
    assert!(body["last_four"].is_null());
    assert_eq!(body["bank_name"], "Updated Bank");
    assert_eq!(body["color"], "#FF00AA");
    assert_eq!(body["included_in_budget"], false);
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn put_account_validates_credit_limit_and_handles_400_404_410() {
    let fx = RoleMatrixFixture::new();
    let cash = seed_account(
        fx.family_id,
        &fx.owner,
        "Cash",
        AccountKind::Cash,
        "USD",
        dec!(10),
        None,
    )
    .unwrap();
    let mut deleted = seed_account(
        fx.family_id,
        &fx.owner,
        "Closed",
        AccountKind::Cash,
        "USD",
        dec!(0),
        None,
    )
    .unwrap();
    soft_delete_seed(&mut deleted, &fx.owner).unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        cash.clone(),
        deleted.clone(),
    ]));
    let app = test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );
    let valid_body = json!({"name": "Updated", "included_in_budget": true}).to_string();

    let req = put_req(
        "/accounts/bad-id",
        fx.owner.user_id,
        &fx.family_header(),
        &valid_body,
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::BAD_REQUEST,
        "INVALID_ACCOUNT_ID",
    )
    .await
    .unwrap();

    let req = put_req(
        &format!("/accounts/{}", AccountId::new_v4()),
        fx.owner.user_id,
        &fx.family_header(),
        &valid_body,
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND")
        .await
        .unwrap();

    let req = put_req(
        &format!("/accounts/{}", deleted.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &valid_body,
    )
    .unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "ACCOUNT_DELETED")
        .await
        .unwrap();

    let with_limit =
        json!({"name": "Cash", "credit_limit": "500.00", "included_in_budget": true}).to_string();
    let req = put_req(
        &format!("/accounts/{}", cash.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &with_limit,
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CREDIT_LIMIT_NOT_ALLOWED",
    )
    .await
    .unwrap();

    let neg_limit =
        json!({"name": "Cash", "credit_limit": "-5.00", "included_in_budget": true}).to_string();
    let req = put_req(
        &format!("/accounts/{}", cash.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &neg_limit,
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "NEGATIVE_AMOUNT",
    )
    .await
    .unwrap();

    let bad_scale =
        json!({"name": "Cash", "credit_limit": "10.12345", "included_in_budget": true}).to_string();
    let req = put_req(
        &format!("/accounts/{}", cash.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &bad_scale,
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
}

#[tokio::test]
async fn put_account_role_matrix_owner_and_account_owner_only() {
    let fx = RoleMatrixFixture::new();
    let child_acc = seed_account(
        fx.family_id,
        &fx.child,
        "Child Wallet",
        AccountKind::Cash,
        "USD",
        dec!(5),
        None,
    )
    .unwrap();
    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![child_acc.clone()]));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );
    let uri = format!("/accounts/{}", child_acc.id());
    let body = json!({"name": "Updated Wallet", "included_in_budget": true}).to_string();

    for allowed in [&fx.child, &fx.owner] {
        let req = put_req(&uri, allowed.user_id, &fx.family_header(), &body).unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }
    for denied in [
        &fx.member,
        &fx.guest_none,
        &fx.guest_view,
        &fx.guest_manage,
        &fx.guest_both,
    ] {
        let req = put_req(&uri, denied.user_id, &fx.family_header(), &body).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn delete_account_soft_deletes_with_204_zero_events_and_rejects_repeat_with_410() {
    let fx = RoleMatrixFixture::new();
    let acc = seed_account(
        fx.family_id,
        &fx.guest_manage,
        "Guest Wallet",
        AccountKind::Cash,
        "USD",
        dec!(10),
        None,
    )
    .unwrap();
    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![acc.clone()]));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        Arc::clone(&repo),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );
    let uri = format!("/accounts/{}", acc.id());

    let req = delete_req(&uri, fx.guest_manage.user_id, &fx.family_header()).unwrap();
    let resp = send(app.clone(), req).await.unwrap();
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    assert!(resp.body.is_empty());
    assert_security_headers(&resp.headers).unwrap();
    assert!(repo.stored_account(acc.id()).await.unwrap().is_deleted());
    assert!(spy.events().await.is_empty());

    let repeat = delete_req(&uri, fx.guest_manage.user_id, &fx.family_header()).unwrap();
    assert_problem(app.clone(), repeat, StatusCode::GONE, "ACCOUNT_DELETED")
        .await
        .unwrap();

    let bad_id = delete_req(
        "/accounts/invalid-uuid",
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        bad_id,
        StatusCode::BAD_REQUEST,
        "INVALID_ACCOUNT_ID",
    )
    .await
    .unwrap();

    let missing = delete_req(
        &format!("/accounts/{}", AccountId::new_v4()),
        fx.owner.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_problem(app, missing, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND")
        .await
        .unwrap();
}

#[tokio::test]
async fn delete_account_role_matrix_owner_and_account_owner_only() {
    let fx = RoleMatrixFixture::new();
    let child_acc = seed_account(
        fx.family_id,
        &fx.child,
        "Child Wallet",
        AccountKind::Cash,
        "USD",
        dec!(5),
        None,
    )
    .unwrap();
    let member_acc = seed_account(
        fx.family_id,
        &fx.member,
        "Member Wallet",
        AccountKind::Cash,
        "USD",
        dec!(5),
        None,
    )
    .unwrap();
    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        child_acc.clone(),
        member_acc.clone(),
    ]));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::clone(&spy),
    );
    let child_uri = format!("/accounts/{}", child_acc.id());

    for denied in [
        &fx.member,
        &fx.guest_none,
        &fx.guest_view,
        &fx.guest_manage,
        &fx.guest_both,
    ] {
        let req = delete_req(&child_uri, denied.user_id, &fx.family_header()).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    let owner_del = delete_req(&child_uri, fx.owner.user_id, &fx.family_header()).unwrap();
    assert_eq!(
        send(app.clone(), owner_del).await.unwrap().status,
        StatusCode::NO_CONTENT
    );

    let self_del = delete_req(
        &format!("/accounts/{}", member_acc.id()),
        fx.member.user_id,
        &fx.family_header(),
    )
    .unwrap();
    assert_eq!(
        send(app, self_del).await.unwrap().status,
        StatusCode::NO_CONTENT
    );
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn auth_middleware_rejects_missing_claims_headers_and_non_members() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let app = test_app(
        repo,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    let no_claims = get_req("/accounts", None, Some(&fx.family_header())).unwrap();
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap();

    let no_header = get_req("/accounts", Some(fx.owner.user_id), None).unwrap();
    assert_problem(
        app.clone(),
        no_header,
        StatusCode::BAD_REQUEST,
        "MISSING_FAMILY_ID",
    )
    .await
    .unwrap();

    let bad_header = get_req("/accounts", Some(fx.owner.user_id), Some("not-a-uuid")).unwrap();
    assert_problem(
        app.clone(),
        bad_header,
        StatusCode::BAD_REQUEST,
        "INVALID_FAMILY_ID",
    )
    .await
    .unwrap();

    let outsider = get_req(
        "/accounts",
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
        "/accounts",
        Some(fx.removed_member.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(app, removed, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY")
        .await
        .unwrap();
}

#[tokio::test]
async fn derived_current_balance_on_get_list_get_by_id_and_put_covers_negative_fx_snapshots_and_amendments()
 {
    let fx = RoleMatrixFixture::new();
    let usd_card = seed_account(
        fx.family_id,
        &fx.owner,
        "USD Card",
        AccountKind::CreditCard,
        "USD",
        dec!(-100.00),
        Some(dec!(5000.00)),
    )
    .unwrap();
    let eur_bank = seed_account(
        fx.family_id,
        &fx.owner,
        "EUR Bank",
        AccountKind::BankAccount,
        "EUR",
        dec!(500.00),
        None,
    )
    .unwrap();

    // October snapshot for USD Card closes at -250.00 (already includes October activity).
    let oct_snap = seed_snapshot(
        fx.family_id,
        usd_card.id(),
        "2026-10",
        dec!(-250.00),
        "USD",
        Utc.with_ymd_and_hms(2026, 11, 1, 0, 5, 0).unwrap(),
    )
    .unwrap();

    // Movements:
    // 1. Pre-snapshot USD expense (2026-10-15) -> must be ignored because <= 2026-10 end_of_month.
    // 2. Post-snapshot cross-currency transfer (2026-11-05): USD Card -> EUR Bank (100 USD -> 92 EUR).
    // 3. Post-snapshot amendment of an October $40 expense to $25 on USD Card (2026-11-10):
    //    Reversal credits USD Card +40.00, Corrected debits USD Card -25.00 -> net +15.00.
    // Expected USD Card balance: -250.00 - 100.00 + 40.00 - 25.00 = -335.00.
    // Expected EUR Bank balance (no snapshot): 500.00 + 92.00 = 592.00.
    let movements = vec![
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 10, 15, 10, 0, 0).unwrap(),
                Some(usd_card.id()),
                None,
                dec!(40.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap(),
                Some(usd_card.id()),
                Some(eur_bank.id()),
                dec!(100.00),
                "USD",
                Some((dec!(92.00), "EUR")),
            )
            .unwrap(),
        ),
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 11, 10, 9, 0, 0).unwrap(),
                None,
                Some(usd_card.id()),
                dec!(40.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 11, 10, 9, 0, 1).unwrap(),
                Some(usd_card.id()),
                None,
                dec!(25.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
    ];

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        usd_card.clone(),
        eur_bank.clone(),
    ]));
    let snap_repo = Arc::new(InMemorySnapshotRepo::with_snapshots(vec![oct_snap]));
    let balance_reader = Arc::new(InMemoryBalanceReader::with_snapshots_and_movements(
        snap_repo.snapshots_handle(),
        movements,
    ));
    let app = test_app_with_ledger(
        repo,
        snap_repo,
        balance_reader,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // GET /accounts
    let req = get_req(
        "/accounts",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    let items = body["items"].as_array().unwrap();
    let usd_item = items
        .iter()
        .find(|i| i["id"] == usd_card.id().to_string())
        .unwrap();
    let eur_item = items
        .iter()
        .find(|i| i["id"] == eur_bank.id().to_string())
        .unwrap();
    assert_eq!(
        usd_item["opening_balance"],
        json!({"amount": "-100.00", "currency": "USD"})
    );
    assert_eq!(
        usd_item["current_balance"],
        json!({"amount": "-335.00", "currency": "USD"})
    );
    assert_eq!(
        eur_item["opening_balance"],
        json!({"amount": "500.00", "currency": "EUR"})
    );
    assert_eq!(
        eur_item["current_balance"],
        json!({"amount": "592.00", "currency": "EUR"})
    );

    // GET /accounts/{id}
    let req = get_req(
        &format!("/accounts/{}", usd_card.id()),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["current_balance"],
        json!({"amount": "-335.00", "currency": "USD"})
    );

    // PUT /accounts/{id} returns live derived current_balance (not opening_balance)
    let put_body = json!({
        "name": "USD Card Updated",
        "credit_limit": "6000.00",
        "included_in_budget": true
    })
    .to_string();
    let req = put_req(
        &format!("/accounts/{}", usd_card.id()),
        fx.owner.user_id,
        &fx.family_header(),
        &put_body,
    )
    .unwrap();
    let (status, _, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "USD Card Updated");
    assert_eq!(
        body["opening_balance"],
        json!({"amount": "-100.00", "currency": "USD"})
    );
    assert_eq!(
        body["current_balance"],
        json!({"amount": "-335.00", "currency": "USD"})
    );
}

#[tokio::test]
async fn get_account_snapshots_paginates_keyset_and_enforces_default_limit_24() {
    let fx = RoleMatrixFixture::new();
    let account = seed_account(
        fx.family_id,
        &fx.owner,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        dec!(100.00),
        None,
    )
    .unwrap();

    // Seed 26 monthly snapshots (2024-01 through 2026-02).
    let mut snapshots = Vec::new();
    let computed = Utc.with_ymd_and_hms(2026, 3, 1, 0, 5, 0).unwrap();
    for idx in 0..26_u32 {
        let year = 2024 + (idx / 12) as i32;
        let month = (idx % 12) + 1;
        let ym = format!("{year:04}-{month:02}");
        snapshots.push(
            seed_snapshot(
                fx.family_id,
                account.id(),
                &ym,
                dec!(100.00) + rust_decimal::Decimal::from(idx),
                "USD",
                computed,
            )
            .unwrap(),
        );
    }

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![account.clone()]));
    let snap_repo = Arc::new(InMemorySnapshotRepo::with_snapshots(snapshots));
    let app = test_app_with_ledger(
        repo,
        snap_repo,
        Arc::new(InMemoryBalanceReader::default()),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // Default limit = 24 -> page 1 has 24 items (2026-02..2024-03), has_more = true.
    let base_uri = format!("/accounts/{}/snapshots", account.id());
    let req = get_req(&base_uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
    let (status, headers, page1) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    let items1 = page1["items"].as_array().unwrap();
    assert_eq!(items1.len(), 24);
    assert_eq!(items1[0]["year_month"], "2026-02");
    assert_eq!(items1[0]["account_id"], account.id().to_string());
    assert_eq!(
        items1[0]["closing_balance"],
        json!({"amount": "125.00", "currency": "USD"})
    );
    assert!(items1[0]["id"].as_str().is_some());
    assert!(items1[0]["as_of"].as_str().is_some());
    assert!(items1[0]["computed_at"].as_str().is_some());
    assert_eq!(items1[23]["year_month"], "2024-03");
    assert_eq!(page1["has_more"], true);
    let cursor1 = page1["next_cursor"].as_str().unwrap();

    // Page 2 via next_cursor -> remaining 2 items (2024-02, 2024-01), has_more = false.
    let req = get_req(
        &format!("{base_uri}?cursor={cursor1}"),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, page2) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let items2 = page2["items"].as_array().unwrap();
    assert_eq!(items2.len(), 2);
    assert_eq!(items2[0]["year_month"], "2024-02");
    assert_eq!(items2[1]["year_month"], "2024-01");
    assert_eq!(page2["has_more"], false);
    assert!(page2["next_cursor"].is_null());

    // Explicit small limit = 2 walks strictly descending without overlap.
    let req = get_req(
        &format!("{base_uri}?limit=2"),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, small1) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(small1["items"].as_array().unwrap().len(), 2);
    assert_eq!(small1["items"][0]["year_month"], "2026-02");
    assert_eq!(small1["items"][1]["year_month"], "2026-01");
    assert_eq!(small1["has_more"], true);

    let next_cur = small1["next_cursor"].as_str().unwrap();
    let req = get_req(
        &format!("{base_uri}?limit=2&cursor={next_cur}"),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, small2) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(small2["items"][0]["year_month"], "2025-12");
    assert_eq!(small2["items"][1]["year_month"], "2025-11");
    assert_eq!(small2["has_more"], true);
}

#[tokio::test]
async fn get_account_snapshots_errors_and_seven_actor_rbac_matrix() {
    let fx = RoleMatrixFixture::new();
    let member_acc = seed_account(
        fx.family_id,
        &fx.member,
        "Member Checking",
        AccountKind::BankAccount,
        "USD",
        dec!(200.00),
        None,
    )
    .unwrap();
    let child_acc = seed_account(
        fx.family_id,
        &fx.child,
        "Child Cash",
        AccountKind::Cash,
        "USD",
        dec!(25.00),
        None,
    )
    .unwrap();
    let mut deleted_acc = seed_account(
        fx.family_id,
        &fx.member,
        "Closed Card",
        AccountKind::Cash,
        "USD",
        dec!(0.00),
        None,
    )
    .unwrap();
    soft_delete_seed(&mut deleted_acc, &fx.member).unwrap();
    let other_fam_acc = seed_account(
        fx.other_family_id,
        &fx.owner,
        "Other Family",
        AccountKind::Cash,
        "USD",
        dec!(50.00),
        None,
    )
    .unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        member_acc.clone(),
        child_acc.clone(),
        deleted_acc.clone(),
        other_fam_acc.clone(),
    ]));
    let app = test_app_with_ledger(
        repo,
        Arc::new(InMemorySnapshotRepo::default()),
        Arc::new(InMemoryBalanceReader::default()),
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // 7-actor RBAC matrix on member_acc
    let member_uri = format!("/accounts/{}/snapshots", member_acc.id());
    for allowed in [&fx.owner, &fx.member, &fx.guest_view, &fx.guest_both] {
        let req = get_req(
            &member_uri,
            Some(allowed.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        let (status, headers, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers).unwrap();
        assert_eq!(body["items"].as_array().unwrap().len(), 0);
        assert_eq!(body["has_more"], false);
        assert!(body["next_cursor"].is_null());
    }
    for denied in [&fx.child, &fx.guest_manage, &fx.guest_none] {
        let req = get_req(&member_uri, Some(denied.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    // Child can view own account's snapshots
    let child_uri = format!("/accounts/{}/snapshots", child_acc.id());
    let req = get_req(
        &child_uri,
        Some(fx.child.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, _) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);

    // 400 INVALID_ACCOUNT_ID
    let req = get_req(
        "/accounts/not-a-uuid/snapshots",
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    assert_problem(
        app.clone(),
        req,
        StatusCode::BAD_REQUEST,
        "INVALID_ACCOUNT_ID",
    )
    .await
    .unwrap();

    // 400 INVALID_CURSOR (malformed base64, invalid JSON, year out of 1970..=9999)
    let out_of_range_cursor = PageCursor::new(
        Utc.with_ymd_and_hms(1969, 12, 31, 23, 59, 59).unwrap(),
        Uuid::now_v7(),
    )
    .encode();
    for bad_cursor in ["not-valid!!", "aW52YWxpZA", "", &out_of_range_cursor] {
        let req = get_req(
            &format!("{member_uri}?cursor={bad_cursor}"),
            Some(fx.owner.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_CURSOR")
            .await
            .unwrap();
    }

    // 400 INVALID_PAGE_LIMIT (0, 51, non-integer, negative, empty)
    for bad_limit in ["0", "51", "abc", "-5", ""] {
        let req = get_req(
            &format!("{member_uri}?limit={bad_limit}"),
            Some(fx.owner.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::BAD_REQUEST,
            "INVALID_PAGE_LIMIT",
        )
        .await
        .unwrap();
    }

    // 404 ACCOUNT_NOT_FOUND (missing + cross-tenant isolation)
    for missing_id in [AccountId::new_v4(), other_fam_acc.id()] {
        let req = get_req(
            &format!("/accounts/{missing_id}/snapshots"),
            Some(fx.owner.user_id),
            Some(&fx.family_header()),
        )
        .unwrap();
        assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND")
            .await
            .unwrap();
    }

    // 410 ACCOUNT_DELETED (and 403 for non-viewer on deleted account)
    let del_uri = format!("/accounts/{}/snapshots", deleted_acc.id());
    let req = get_req(&del_uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "ACCOUNT_DELETED")
        .await
        .unwrap();

    let req = get_req(&del_uri, Some(fx.child.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
}

#[tokio::test]
async fn snapshot_service_computes_persists_idempotently_and_emits_events_for_account_and_family() {
    let fx = RoleMatrixFixture::new();
    let acc1 = seed_account(
        fx.family_id,
        &fx.owner,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        dec!(1000.00),
        None,
    )
    .unwrap();
    let acc2 = seed_account(
        fx.family_id,
        &fx.member,
        "Card",
        AccountKind::CreditCard,
        "USD",
        dec!(-50.00),
        Some(dec!(2000.00)),
    )
    .unwrap();
    let mut deleted_acc = seed_account(
        fx.family_id,
        &fx.owner,
        "Closed",
        AccountKind::Cash,
        "USD",
        dec!(10.00),
        None,
    )
    .unwrap();
    soft_delete_seed(&mut deleted_acc, &fx.owner).unwrap();
    let other_fam_acc = seed_account(
        fx.other_family_id,
        &fx.owner,
        "Other",
        AccountKind::Cash,
        "USD",
        dec!(500.00),
        None,
    )
    .unwrap();

    let movements = vec![
        // October movements
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap(),
                Some(acc1.id()),
                None,
                dec!(200.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap(),
                Some(acc2.id()),
                None,
                dec!(75.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        // November movement (must be excluded from October snapshot, included in November snapshot)
        (
            fx.family_id,
            seed_movement(
                Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap(),
                None,
                Some(acc1.id()),
                dec!(350.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
    ];

    let account_repo = InMemoryAccountRepo::with_accounts(vec![
        acc1.clone(),
        acc2.clone(),
        deleted_acc.clone(),
        other_fam_acc.clone(),
    ]);
    let snapshot_repo = InMemorySnapshotRepo::with_state(
        vec![
            acc1.clone(),
            acc2.clone(),
            deleted_acc.clone(),
            other_fam_acc.clone(),
        ],
        Vec::new(),
        movements,
    );
    let spy = SpyPublisher::new();
    let oct = YearMonth::from_ym(2026, 10).unwrap();
    let nov = YearMonth::from_ym(2026, 11).unwrap();
    let too_early_oct = Utc.with_ymd_and_hms(2026, 11, 1, 0, 5, 0).unwrap();
    let now_oct = Utc.with_ymd_and_hms(2026, 11, 1, 0, 10, 0).unwrap();
    let now_nov = Utc.with_ymd_and_hms(2026, 12, 1, 0, 10, 0).unwrap();

    // Reject October snapshot while still inside 6-minute WATERMARK_LAG (`MonthNotClosed`).
    let early_err = compute_and_store_account_snapshot(
        &snapshot_repo,
        &spy,
        fx.family_id,
        acc1.id(),
        oct,
        too_early_oct,
    )
    .await
    .unwrap_err();
    assert!(matches!(early_err, DomainError::MonthNotClosed { year_month } if year_month == oct));
    assert!(spy.events().await.is_empty());

    // Compute family snapshots for October (skips deleted_acc and other_fam_acc).
    let oct_snaps = compute_and_store_family_snapshots(
        &account_repo,
        &snapshot_repo,
        &spy,
        fx.family_id,
        oct,
        now_oct,
    )
    .await
    .unwrap();
    assert_eq!(oct_snaps.len(), 2);
    let s1 = oct_snaps
        .iter()
        .find(|s| s.account_id() == acc1.id())
        .unwrap();
    let s2 = oct_snaps
        .iter()
        .find(|s| s.account_id() == acc2.id())
        .unwrap();
    assert_eq!(s1.closing_balance().amount(), dec!(800.00));
    assert_eq!(s1.as_of(), too_early_oct - chrono::Duration::minutes(1)); // 00:04:00Z
    assert_eq!(s2.closing_balance().amount(), dec!(-125.00));
    assert_eq!(snapshot_repo.all_snapshots().await.len(), 2);

    let events = spy.events().await;
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| matches!(
        e,
        DomainEvent::AccountBalanceSnapshotted { family_id, year_month, .. }
            if *family_id == fx.family_id && *year_month == oct
    )));

    // Idempotent re-run for acc1 October preserves the persisted snapshot ID (R6) without duplicate rows.
    let recomputed = compute_and_store_account_snapshot(
        &snapshot_repo,
        &spy,
        fx.family_id,
        acc1.id(),
        oct,
        now_oct,
    )
    .await
    .unwrap();
    assert_eq!(recomputed.id(), s1.id());
    assert_eq!(recomputed.closing_balance().amount(), dec!(800.00));
    assert_eq!(snapshot_repo.all_snapshots().await.len(), 2);

    // Chained November snapshot uses October (800) + November inflow (350) = 1150.
    let nov_snap = compute_and_store_account_snapshot(
        &snapshot_repo,
        &spy,
        fx.family_id,
        acc1.id(),
        nov,
        now_nov,
    )
    .await
    .unwrap();
    assert_eq!(nov_snap.closing_balance().amount(), dec!(1150.00));
    assert_eq!(snapshot_repo.all_snapshots().await.len(), 3);

    // Backdated October +100 movement created on 2026-12-02 causes October close rebuild
    // to carry forward into existing November snapshot (800->900, 1150->1250) preserving both IDs.
    snapshot_repo
        .push_movement(
            fx.family_id,
            seed_movement_with_lifecycle(
                Utc.with_ymd_and_hms(2026, 10, 25, 12, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 12, 2, 9, 0, 0).unwrap(),
                None,
                None,
                Some(acc1.id()),
                dec!(100.00),
                "USD",
                None,
            )
            .unwrap(),
        )
        .await;
    let now_after_backdate = Utc.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap();
    let rebuilt_oct = compute_and_store_account_snapshot(
        &snapshot_repo,
        &spy,
        fx.family_id,
        acc1.id(),
        oct,
        now_after_backdate,
    )
    .await
    .unwrap();
    assert_eq!(rebuilt_oct.id(), s1.id());
    assert_eq!(rebuilt_oct.closing_balance().amount(), dec!(900.00));
    let nov_after = snapshot_repo
        .all_snapshots()
        .await
        .into_iter()
        .find(|s| s.account_id() == acc1.id() && s.year_month() == nov)
        .unwrap();
    assert_eq!(nov_after.id(), nov_snap.id());
    assert_eq!(nov_after.closing_balance().amount(), dec!(1250.00));

    // Missing or cross-tenant account returns AccountNotFound with 0 new events.
    let events_before = spy.events().await.len();
    let err = compute_and_store_account_snapshot(
        &snapshot_repo,
        &spy,
        fx.family_id,
        other_fam_acc.id(),
        oct,
        now_oct,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, DomainError::AccountNotFound { .. }));
    assert_eq!(spy.events().await.len(), events_before);

    // Best-effort publish: EventBridge failure still persists and returns Ok.
    let failing_pub = SpyPublisher::failing("eventbridge down");
    let res = compute_and_store_account_snapshot(
        &snapshot_repo,
        &failing_pub,
        fx.family_id,
        acc2.id(),
        nov,
        now_nov,
    )
    .await
    .unwrap();
    assert_eq!(res.closing_balance().amount(), dec!(-125.00));
    assert_eq!(snapshot_repo.all_snapshots().await.len(), 4);
}

#[tokio::test]
async fn get_account_derives_exact_balance_with_watermark_terms_b_and_c_before_worker_rebuild() {
    let fx = RoleMatrixFixture::new();
    let account = seed_account(
        fx.family_id,
        &fx.owner,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        dec!(1000.00),
        None,
    )
    .unwrap();

    // October snapshot closed at 950 (opening 1000 - 100 expense + 50 income), watermarked as_of = 00:04Z.
    let oct_snap = seed_snapshot_with_as_of(
        fx.family_id,
        account.id(),
        "2026-10",
        dec!(950.00),
        "USD",
        Utc.with_ymd_and_hms(2026, 11, 1, 0, 4, 0).unwrap(),
        Utc.with_ymd_and_hms(2026, 11, 1, 0, 10, 0).unwrap(),
    )
    .unwrap();

    let movements = vec![
        // Already folded (-100) then remains active -> ignored by term (a)/(b)/(c)
        (
            fx.family_id,
            seed_movement_with_lifecycle(
                Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap(),
                None,
                Some(account.id()),
                None,
                dec!(100.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        // Term (b): backdated October amend after as_of (+100 reversal - 60 corrected = +40 net)
        (
            fx.family_id,
            seed_movement_with_lifecycle(
                Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 11, 5, 9, 0, 0).unwrap(),
                None,
                None,
                Some(account.id()),
                dec!(100.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        (
            fx.family_id,
            seed_movement_with_lifecycle(
                Utc.with_ymd_and_hms(2026, 10, 10, 12, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 11, 5, 9, 0, 0).unwrap(),
                None,
                Some(account.id()),
                None,
                dec!(60.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
        // Term (c): +50 income folded at as_of, then soft-deleted on Nov 6 -> subtract 50
        (
            fx.family_id,
            seed_movement_with_lifecycle(
                Utc.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap(),
                Some(Utc.with_ymd_and_hms(2026, 11, 6, 8, 0, 0).unwrap()),
                None,
                Some(account.id()),
                dec!(50.00),
                "USD",
                None,
            )
            .unwrap(),
        ),
    ];

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![account.clone()]));
    let snap_repo = Arc::new(InMemorySnapshotRepo::with_snapshots(vec![oct_snap]));
    let balance_reader = Arc::new(InMemoryBalanceReader::with_snapshots_and_movements(
        snap_repo.snapshots_handle(),
        movements,
    ));
    let app = test_app_with_ledger(
        repo,
        snap_repo,
        balance_reader,
        Arc::new(InMemoryMembershipReader::from_fixture(&fx)),
        Arc::new(SpyPublisher::new()),
    );

    // Expected: 950 + 40 (term b) - 50 (term c) = 940.00
    let req = get_req(
        &format!("/accounts/{}", account.id()),
        Some(fx.owner.user_id),
        Some(&fx.family_header()),
    )
    .unwrap();
    let (status, _, body) = send_json(app, req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["current_balance"],
        json!({"amount": "940.00", "currency": "USD"})
    );
}

fn extract_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["id"].as_str().map(ToOwned::to_owned))
        .collect()
}
