//! Layer 2b Axum `oneshot()` integration tests for `accounts_service`.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use rust_decimal_macros::dec;
use serde_json::{Value, json};

use common::{
    InMemoryAccountRepo, InMemoryMembershipReader, RoleMatrixFixture, TestActor, assert_problem,
    assert_security_headers, delete_req, get_req, post_req, put_req, seed_account, send, send_json,
    soft_delete_seed, test_app,
};
use domain::{
    events::DomainEvent,
    value_objects::{AccountId, AccountKind, MemberId},
};
use infrastructure::events::SpyPublisher;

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
    let req = post_req("/accounts", fx.member.user_id, &fx.family_header(), &payload.to_string()).unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();

    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["family_id"], fx.family_id.to_string());
    assert_eq!(body["owner_member_id"], fx.member.member_id.to_string());
    assert_eq!(body["name"], "Sapphire Reserve");
    assert_eq!(body["kind"], "credit_card");
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["opening_balance"], json!({"amount": "-1250.50", "currency": "USD"}));
    assert_eq!(body["current_balance"], json!({"amount": "-1250.50", "currency": "USD"}));
    assert_eq!(body["credit_limit"], json!({"amount": "15000.00", "currency": "USD"}));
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
    let req = post_req("/accounts", fx.child.user_id, &fx.family_header(), &payload.to_string()).unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();

    assert_eq!(status, StatusCode::CREATED);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["opening_balance"], json!({"amount": "0", "currency": "EUR"}));
    assert_eq!(body["current_balance"], json!({"amount": "0", "currency": "EUR"}));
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
        let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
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
    let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &valid.to_string()).unwrap();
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
        let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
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
        let req = post_req("/accounts", actor.user_id, &fx.family_header(), &payload.to_string()).unwrap();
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
        let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
        assert_problem(
            app.clone(),
            req,
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVARIANT_VIOLATION",
        )
        .await
        .unwrap();
    }

    let neg_limit = json!({"name": "CC", "kind": "credit_card", "currency": "USD", "credit_limit": "-1.00"});
    let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &neg_limit.to_string()).unwrap();
    assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "NEGATIVE_AMOUNT")
        .await
        .unwrap();

    let bad_json = post_req("/accounts", fx.owner.user_id, &fx.family_header(), "{invalid").unwrap();
    assert_problem(app.clone(), bad_json, StatusCode::BAD_REQUEST, "INVALID_JSON")
        .await
        .unwrap();

    let vo_cases = [
        (json!({"name": "   ", "kind": "cash", "currency": "USD"}), "INVALID_ACCOUNT_NAME"),
        (json!({"name": "Cash", "kind": "cash", "currency": "usd"}), "INVALID_CURRENCY_CODE"),
        (json!({"name": "Cash", "kind": "cash", "currency": "US"}), "INVALID_CURRENCY_CODE"),
        (json!({"name": "Cash", "kind": "cash", "currency": "USD", "bank_name": ""}), "INVALID_BANK_NAME"),
        (json!({"name": "Cash", "kind": "cash", "currency": "USD", "last_four": "12ab"}), "INVALID_LAST_FOUR"),
        (json!({"name": "Cash", "kind": "cash", "currency": "USD", "color": "blue"}), "INVALID_HEX_COLOR"),
    ];
    for (payload, expected_code) in vo_cases {
        let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, expected_code)
            .await
            .unwrap();
    }
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn post_accounts_zero_events_on_repo_failure_and_best_effort_publish_failure_returns_201() {
    let fx = RoleMatrixFixture::new();
    let failing_repo = Arc::new(InMemoryAccountRepo::failing_on_write(vec![], "secret db conn error"));
    let membership = Arc::new(InMemoryMembershipReader::from_fixture(&fx));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(failing_repo, Arc::clone(&membership), Arc::clone(&spy));

    let payload = json!({"name": "Primary", "kind": "bank_account", "currency": "USD"});
    let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
    let body = assert_problem(app, req, StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR")
        .await
        .unwrap();
    assert!(!body["detail"].as_str().unwrap().contains("secret db conn error"));
    assert!(spy.events().await.is_empty());

    let ok_repo = Arc::new(InMemoryAccountRepo::default());
    let failing_spy = Arc::new(SpyPublisher::failing("eventbridge unavailable"));
    let app = test_app(ok_repo, membership, failing_spy);
    let req = post_req("/accounts", fx.owner.user_id, &fx.family_header(), &payload.to_string()).unwrap();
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
        let req = post_req("/accounts", actor.user_id, &fx.family_header(), &payload.to_string()).unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["owner_member_id"], actor.member_id.to_string());
    }
    for denied in [&fx.guest_none, &fx.guest_view] {
        let payload = json!({"name": "Denied", "kind": "cash", "currency": "USD"});
        let req = post_req("/accounts", denied.user_id, &fx.family_header(), &payload.to_string()).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }
    assert_eq!(spy.events().await.len(), 5);
}

#[tokio::test]
async fn get_accounts_respects_include_deleted_and_rejects_malformed_query() {
    let fx = RoleMatrixFixture::new();
    let active = seed_account(fx.family_id, &fx.owner, "Active", AccountKind::BankAccount, "USD", dec!(500.00), None).unwrap();
    let mut deleted = seed_account(fx.family_id, &fx.owner, "Closed", AccountKind::Cash, "USD", dec!(0.00), None).unwrap();
    soft_delete_seed(&mut deleted, &fx.owner).unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![active.clone(), deleted.clone()]));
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

    let req = get_req("/accounts?include_deleted=true", Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let closed_item = items.iter().find(|i| i["id"] == deleted.id().to_string()).unwrap();
    assert!(closed_item["deleted_at"].as_str().is_some());

    for bad_uri in [
        "/accounts?include_deleted=maybe",
        "/accounts?include_deleted=1",
        "/accounts?include_deleted=",
    ] {
        let req = get_req(bad_uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_QUERY_PARAM")
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn get_accounts_role_matrix_filters_visibility_and_enforces_tenant_isolation() {
    let fx = RoleMatrixFixture::new();
    let owner_acc = seed_account(fx.family_id, &fx.owner, "Owner", AccountKind::BankAccount, "USD", dec!(100), None).unwrap();
    let child_acc = seed_account(fx.family_id, &fx.child, "Child", AccountKind::Cash, "USD", dec!(20), None).unwrap();
    let guest_acc = seed_account(fx.family_id, &fx.guest_manage, "GuestOwn", AccountKind::Cash, "USD", dec!(30), None).unwrap();
    let other_fam_acc = seed_account(fx.other_family_id, &fx.owner, "OtherFam", AccountKind::Cash, "USD", dec!(999), None).unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        owner_acc,
        child_acc.clone(),
        guest_acc.clone(),
        other_fam_acc,
    ]));
    let app = test_app(repo, Arc::new(InMemoryMembershipReader::from_fixture(&fx)), Arc::new(SpyPublisher::new()));

    for viewer in [&fx.owner, &fx.member, &fx.guest_view, &fx.guest_both] {
        let req = get_req("/accounts", Some(viewer.user_id), Some(&fx.family_header())).unwrap();
        let (status, _, body) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["items"].as_array().unwrap().len(), 3);
    }

    let req = get_req("/accounts", Some(fx.child.user_id), Some(&fx.family_header())).unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![child_acc.id().to_string()]);

    let req = get_req("/accounts", Some(fx.guest_manage.user_id), Some(&fx.family_header())).unwrap();
    let (status, _, body) = send_json(app.clone(), req).await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(extract_ids(&body), vec![guest_acc.id().to_string()]);

    let req = get_req("/accounts", Some(fx.guest_none.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
        .await
        .unwrap();
}

#[tokio::test]
async fn get_account_by_id_returns_200_400_403_404_410_and_role_matrix() {
    let fx = RoleMatrixFixture::new();
    let member_acc = seed_account(fx.family_id, &fx.member, "Member Card", AccountKind::DebitCard, "USD", dec!(75.25), None).unwrap();
    let mut deleted_acc = seed_account(fx.family_id, &fx.member, "Old Card", AccountKind::Cash, "USD", dec!(0), None).unwrap();
    soft_delete_seed(&mut deleted_acc, &fx.member).unwrap();
    let other_fam_acc = seed_account(fx.other_family_id, &fx.owner, "Other", AccountKind::Cash, "USD", dec!(10), None).unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![
        member_acc.clone(),
        deleted_acc.clone(),
        other_fam_acc.clone(),
    ]));
    let app = test_app(repo, Arc::new(InMemoryMembershipReader::from_fixture(&fx)), Arc::new(SpyPublisher::new()));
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

    let invalid = get_req("/accounts/not-a-uuid", Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), invalid, StatusCode::BAD_REQUEST, "INVALID_ACCOUNT_ID").await.unwrap();

    for missing_id in [AccountId::new_v4(), other_fam_acc.id()] {
        let req = get_req(&format!("/accounts/{missing_id}"), Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
        assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND").await.unwrap();
    }

    let del_uri = format!("/accounts/{}", deleted_acc.id());
    let req = get_req(&del_uri, Some(fx.owner.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "ACCOUNT_DELETED").await.unwrap();

    let req = get_req(&del_uri, Some(fx.child.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE").await.unwrap();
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
    let req = put_req(&uri, fx.member.user_id, &fx.family_header(), &payload.to_string()).unwrap();
    let (status, headers, body) = send_json(app, req).await.unwrap();

    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers).unwrap();
    assert_eq!(body["id"], card.id().to_string());
    assert_eq!(body["family_id"], fx.family_id.to_string());
    assert_eq!(body["owner_member_id"], fx.member.member_id.to_string());
    assert_eq!(body["kind"], "credit_card");
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["opening_balance"], json!({"amount": "-250.00", "currency": "USD"}));
    assert_eq!(body["name"], "Renamed Card");
    assert_eq!(body["credit_limit"], json!({"amount": "7500.50", "currency": "USD"}));
    assert!(body["last_four"].is_null());
    assert_eq!(body["bank_name"], "Updated Bank");
    assert_eq!(body["color"], "#FF00AA");
    assert_eq!(body["included_in_budget"], false);
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn put_account_validates_credit_limit_and_handles_400_404_410() {
    let fx = RoleMatrixFixture::new();
    let cash = seed_account(fx.family_id, &fx.owner, "Cash", AccountKind::Cash, "USD", dec!(10), None).unwrap();
    let mut deleted = seed_account(fx.family_id, &fx.owner, "Closed", AccountKind::Cash, "USD", dec!(0), None).unwrap();
    soft_delete_seed(&mut deleted, &fx.owner).unwrap();

    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![cash.clone(), deleted.clone()]));
    let app = test_app(repo, Arc::new(InMemoryMembershipReader::from_fixture(&fx)), Arc::new(SpyPublisher::new()));
    let valid_body = json!({"name": "Updated", "included_in_budget": true}).to_string();

    let req = put_req("/accounts/bad-id", fx.owner.user_id, &fx.family_header(), &valid_body).unwrap();
    assert_problem(app.clone(), req, StatusCode::BAD_REQUEST, "INVALID_ACCOUNT_ID").await.unwrap();

    let req = put_req(&format!("/accounts/{}", AccountId::new_v4()), fx.owner.user_id, &fx.family_header(), &valid_body).unwrap();
    assert_problem(app.clone(), req, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND").await.unwrap();

    let req = put_req(&format!("/accounts/{}", deleted.id()), fx.owner.user_id, &fx.family_header(), &valid_body).unwrap();
    assert_problem(app.clone(), req, StatusCode::GONE, "ACCOUNT_DELETED").await.unwrap();

    let with_limit = json!({"name": "Cash", "credit_limit": "500.00", "included_in_budget": true}).to_string();
    let req = put_req(&format!("/accounts/{}", cash.id()), fx.owner.user_id, &fx.family_header(), &with_limit).unwrap();
    assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "CREDIT_LIMIT_NOT_ALLOWED").await.unwrap();

    let neg_limit = json!({"name": "Cash", "credit_limit": "-5.00", "included_in_budget": true}).to_string();
    let req = put_req(&format!("/accounts/{}", cash.id()), fx.owner.user_id, &fx.family_header(), &neg_limit).unwrap();
    assert_problem(app.clone(), req, StatusCode::UNPROCESSABLE_ENTITY, "NEGATIVE_AMOUNT").await.unwrap();

    let bad_scale = json!({"name": "Cash", "credit_limit": "10.12345", "included_in_budget": true}).to_string();
    let req = put_req(&format!("/accounts/{}", cash.id()), fx.owner.user_id, &fx.family_header(), &bad_scale).unwrap();
    assert_problem(app, req, StatusCode::UNPROCESSABLE_ENTITY, "INVARIANT_VIOLATION").await.unwrap();
}

#[tokio::test]
async fn put_account_role_matrix_owner_and_account_owner_only() {
    let fx = RoleMatrixFixture::new();
    let child_acc = seed_account(fx.family_id, &fx.child, "Child Wallet", AccountKind::Cash, "USD", dec!(5), None).unwrap();
    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![child_acc.clone()]));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, Arc::new(InMemoryMembershipReader::from_fixture(&fx)), Arc::clone(&spy));
    let uri = format!("/accounts/{}", child_acc.id());
    let body = json!({"name": "Updated Wallet", "included_in_budget": true}).to_string();

    for allowed in [&fx.child, &fx.owner] {
        let req = put_req(&uri, allowed.user_id, &fx.family_header(), &body).unwrap();
        let (status, _, _) = send_json(app.clone(), req).await.unwrap();
        assert_eq!(status, StatusCode::OK);
    }
    for denied in [&fx.member, &fx.guest_none, &fx.guest_view, &fx.guest_manage, &fx.guest_both] {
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
    let acc = seed_account(fx.family_id, &fx.guest_manage, "Guest Wallet", AccountKind::Cash, "USD", dec!(10), None).unwrap();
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
    assert_problem(app.clone(), repeat, StatusCode::GONE, "ACCOUNT_DELETED").await.unwrap();

    let bad_id = delete_req("/accounts/invalid-uuid", fx.owner.user_id, &fx.family_header()).unwrap();
    assert_problem(app.clone(), bad_id, StatusCode::BAD_REQUEST, "INVALID_ACCOUNT_ID").await.unwrap();

    let missing = delete_req(&format!("/accounts/{}", AccountId::new_v4()), fx.owner.user_id, &fx.family_header()).unwrap();
    assert_problem(app, missing, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND").await.unwrap();
}

#[tokio::test]
async fn delete_account_role_matrix_owner_and_account_owner_only() {
    let fx = RoleMatrixFixture::new();
    let child_acc = seed_account(fx.family_id, &fx.child, "Child Wallet", AccountKind::Cash, "USD", dec!(5), None).unwrap();
    let member_acc = seed_account(fx.family_id, &fx.member, "Member Wallet", AccountKind::Cash, "USD", dec!(5), None).unwrap();
    let repo = Arc::new(InMemoryAccountRepo::with_accounts(vec![child_acc.clone(), member_acc.clone()]));
    let spy = Arc::new(SpyPublisher::new());
    let app = test_app(repo, Arc::new(InMemoryMembershipReader::from_fixture(&fx)), Arc::clone(&spy));
    let child_uri = format!("/accounts/{}", child_acc.id());

    for denied in [&fx.member, &fx.guest_none, &fx.guest_view, &fx.guest_manage, &fx.guest_both] {
        let req = delete_req(&child_uri, denied.user_id, &fx.family_header()).unwrap();
        assert_problem(app.clone(), req, StatusCode::FORBIDDEN, "INSUFFICIENT_ROLE")
            .await
            .unwrap();
    }

    let owner_del = delete_req(&child_uri, fx.owner.user_id, &fx.family_header()).unwrap();
    assert_eq!(send(app.clone(), owner_del).await.unwrap().status, StatusCode::NO_CONTENT);

    let self_del = delete_req(&format!("/accounts/{}", member_acc.id()), fx.member.user_id, &fx.family_header()).unwrap();
    assert_eq!(send(app, self_del).await.unwrap().status, StatusCode::NO_CONTENT);
    assert!(spy.events().await.is_empty());
}

#[tokio::test]
async fn auth_middleware_rejects_missing_claims_headers_and_non_members() {
    let fx = RoleMatrixFixture::new();
    let repo = Arc::new(InMemoryAccountRepo::default());
    let app = test_app(repo, Arc::new(InMemoryMembershipReader::from_fixture(&fx)), Arc::new(SpyPublisher::new()));

    let no_claims = get_req("/accounts", None, Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), no_claims, StatusCode::UNAUTHORIZED, "MISSING_CLAIMS").await.unwrap();

    let no_header = get_req("/accounts", Some(fx.owner.user_id), None).unwrap();
    assert_problem(app.clone(), no_header, StatusCode::BAD_REQUEST, "MISSING_FAMILY_ID").await.unwrap();

    let bad_header = get_req("/accounts", Some(fx.owner.user_id), Some("not-a-uuid")).unwrap();
    assert_problem(app.clone(), bad_header, StatusCode::BAD_REQUEST, "INVALID_FAMILY_ID").await.unwrap();

    let outsider = get_req("/accounts", Some(fx.outsider_user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app.clone(), outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY").await.unwrap();

    let removed = get_req("/accounts", Some(fx.removed_member.user_id), Some(&fx.family_header())).unwrap();
    assert_problem(app, removed, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY").await.unwrap();
}

fn extract_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["id"].as_str().map(ToOwned::to_owned))
        .collect()
}
