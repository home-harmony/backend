//! Layer 2b Axum `oneshot()` tests of `planning_service` goal CRUD & progress (`SG-01..10`,
//! `SG-25..29`, `SG-34`).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    Fixture, SeedGoal, assert_problem, contribute_req, date, delete_req, get_req, post_req,
    put_req, send, send_json, spec_now, utc,
};
use domain::shared_kernel::AccountId;
use infrastructure::events::SpyPublisher;

fn valid_create_body(fx: &Fixture) -> Value {
    json!({
        "name": "  Summer trip ",
        "target_amount": { "amount": "1200.00", "currency": "EUR" },
        "target_date": "2027-06-01",
        "linked_account_id": fx.g_eur.account_id,
        "color": "#1a2b3c",
        "icon": "plane",
    })
}

#[tokio::test]
async fn sg_01_34_post_get_list_goal_returns_wire_progress_and_rejects_unknown_fields() -> Result<()>
{
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);

    // Unknown computed field rejected (SG-34).
    let mut with_computed = valid_create_body(&fx);
    with_computed["current_saved"] = json!({ "amount": "100.00", "currency": "EUR" });
    assert_problem(
        app.clone(),
        post_req("/goals", fx.member.user_id, &fx.fid(), &with_computed)?,
        StatusCode::BAD_REQUEST,
        "INVALID_JSON",
    )
    .await?;

    // POST /goals -> 201 with 0.00 current_saved, 0.00 progress_percent, on_track pace (SG-01).
    let (status, created) = send_json(
        app.clone(),
        post_req(
            "/goals",
            fx.member.user_id,
            &fx.fid(),
            &valid_create_body(&fx),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["name"], "Summer trip");
    assert_eq!(created["color"], "#1A2B3C");
    assert_eq!(created["status"], "in_progress");
    assert_eq!(
        created["current_saved"],
        json!({ "amount": "0.00", "currency": "EUR" })
    );
    assert_eq!(created["progress_percent"], "0.00");
    assert_eq!(created["pace"], "on_track");
    assert_eq!(created["deleted_at"], Value::Null);
    assert!(spy.events().await.is_empty());

    // Seed G1 (created 2026-12-01) and contribute 100.00 EUR to verify SG-34 numbers.
    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;
    let (c_status, _) = send_json(
        app.clone(),
        contribute_req(
            g1,
            fx.member.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "100.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
            }),
        )?,
    )
    .await?;
    assert_eq!(c_status, StatusCode::CREATED);

    let (g_status, fetched) = send_json(
        app.clone(),
        get_req(&format!("/goals/{g1}"), fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(g_status, StatusCode::OK);
    assert_eq!(
        fetched["target_amount"],
        json!({ "amount": "1200.00", "currency": "EUR" })
    );
    assert_eq!(
        fetched["current_saved"],
        json!({ "amount": "100.00", "currency": "EUR" })
    );
    assert_eq!(fetched["progress_percent"], "8.33");
    assert_eq!(fetched["pace"], "on_track");
    assert_eq!(
        fetched["required_monthly_contribution"],
        json!({ "amount": "220.00", "currency": "EUR" })
    );

    let (list_status, list_body) =
        send_json(app, get_req("/goals", fx.member.user_id, &fx.fid())?).await?;
    assert_eq!(list_status, StatusCode::OK);
    assert_eq!(list_body["items"].as_array().map(Vec::len), Some(2));
    let _ = "SG-34";
    Ok(())
}

#[tokio::test]
async fn sg_02_03_04_05_06_validation_codes_on_create() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);

    // Invalid currency code (SG-03 (d))
    let mut bad_cur = valid_create_body(&fx);
    bad_cur["target_amount"]["currency"] = json!("EURO");
    assert_problem(
        app.clone(),
        post_req("/goals", fx.member.user_id, &fx.fid(), &bad_cur)?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_CURRENCY_CODE",
    )
    .await?;

    // Blank icon (SG-06 (h))
    let mut blank_icon = valid_create_body(&fx);
    blank_icon["icon"] = json!("  ");
    assert_problem(
        app.clone(),
        post_req("/goals", fx.member.user_id, &fx.fid(), &blank_icon)?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_GOAL_ICON",
    )
    .await?;

    // Deleted linked account (SG-05 (d))
    let mut del_acc = valid_create_body(&fx);
    del_acc["linked_account_id"] = json!(fx.d_eur.account_id);
    assert_problem(
        app.clone(),
        post_req("/goals", fx.member.user_id, &fx.fid(), &del_acc)?,
        StatusCode::GONE,
        "ACCOUNT_DELETED",
    )
    .await?;

    // Currency mismatch linked account (SG-05 (e))
    let mut mdl_acc = valid_create_body(&fx);
    mdl_acc["linked_account_id"] = json!(fx.a_mdl.account_id);
    assert_problem(
        app.clone(),
        post_req("/goals", fx.member.user_id, &fx.fid(), &mdl_acc)?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CURRENCY_MISMATCH",
    )
    .await?;

    // Past target_date (SG-04 (d))
    let mut past = valid_create_body(&fx);
    past["target_date"] = json!("2026-12-13");
    assert_problem(
        app.clone(),
        post_req("/goals", fx.member.user_id, &fx.fid(), &past)?,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_TARGET_DATE",
    )
    .await?;

    // Unknown account (SG-05 (c))
    let mut unknown_acc = valid_create_body(&fx);
    unknown_acc["linked_account_id"] = json!(AccountId::new_v4());
    assert_problem(
        app,
        post_req("/goals", fx.member.user_id, &fx.fid(), &unknown_acc)?,
        StatusCode::NOT_FOUND,
        "ACCOUNT_NOT_FOUND",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn sg_07_09_put_goal_update_and_cancel() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);

    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;

    // Unchanged past target_date kept on G2 (`SG-07` (d)).
    let mut g2_seed = SeedGoal::g1(&fx)?;
    g2_seed.name = "Old Goal";
    g2_seed.target_date = Some(date(2026, 12, 1)?);
    g2_seed.created_at = utc(2026, 10, 1, 9, 0)?;
    let g2 = world.seed_goal(g2_seed).await?;

    let (status, g2_upd) = send_json(
        app.clone(),
        put_req(
            &format!("/goals/{g2}"),
            fx.member.user_id,
            &fx.fid(),
            &json!({
                "name": "Old Goal Updated",
                "target_amount": { "amount": "1200.00", "currency": "EUR" },
                "target_date": "2026-12-01",
                "linked_account_id": fx.g_eur.account_id,
            }),
        )?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(g2_upd["target_date"], "2026-12-01");

    // Attempt manual transition to achieved -> 409 GOAL_NOT_ACTIVE (SG-09).
    assert_problem(
        app.clone(),
        put_req(
            &format!("/goals/{g1}"),
            fx.member.user_id,
            &fx.fid(),
            &json!({
                "name": "Summer trip",
                "target_amount": { "amount": "1200.00", "currency": "EUR" },
                "target_date": "2027-06-01",
                "status": "achieved",
            }),
        )?,
        StatusCode::CONFLICT,
        "GOAL_NOT_ACTIVE",
    )
    .await?;

    // Cancel -> 200 with null pace / required_monthly_contribution (SG-09, SG-26).
    let (cancel_status, cancelled) = send_json(
        app.clone(),
        put_req(
            &format!("/goals/{g1}"),
            fx.member.user_id,
            &fx.fid(),
            &json!({
                "name": "Summer trip",
                "target_amount": { "amount": "1200.00", "currency": "EUR" },
                "target_date": "2027-06-01",
                "status": "cancelled",
            }),
        )?,
    )
    .await?;
    assert_eq!(cancel_status, StatusCode::OK);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["pace"], Value::Null);
    assert_eq!(cancelled["required_monthly_contribution"], Value::Null);

    // Cancelled is terminal.
    assert_problem(
        app,
        put_req(
            &format!("/goals/{g1}"),
            fx.member.user_id,
            &fx.fid(),
            &json!({
                "name": "Reopen?",
                "target_amount": { "amount": "1200.00", "currency": "EUR" },
                "status": "in_progress",
            }),
        )?,
        StatusCode::CONFLICT,
        "GOAL_NOT_ACTIVE",
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn sg_10_soft_delete_keeps_contributions_and_hides_goal_everywhere() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);

    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;
    let mut g2_seed = SeedGoal::g1(&fx)?;
    g2_seed.name = "Reserve";
    let g2 = world.seed_goal(g2_seed).await?;

    for idx in 0..2 {
        let resp = send(
            app.clone(),
            contribute_req(
                g1,
                fx.member.user_id,
                &fx.fid(),
                Uuid::new_v4(),
                &json!({
                    "amount": { "amount": format!("{}.00", 50 + idx * 25), "currency": "EUR" },
                    "contributed_date": "2026-12-14",
                    "source_account_id": fx.a_eur.account_id,
                }),
            )?,
        )
        .await?;
        assert_eq!(resp.status, StatusCode::CREATED);
    }

    let del = send(
        app.clone(),
        delete_req(&format!("/goals/{g1}"), fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(del.status, StatusCode::NO_CONTENT);
    // Contributions preserved in persistence (SG-10).
    assert_eq!(world.contributions.lock().await.len(), 2);

    // List only shows G2.
    let (list_status, list_body) = send_json(
        app.clone(),
        get_req("/goals", fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(list_status, StatusCode::OK);
    let items = list_body["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], g2.to_string());

    // Subsequent calls on G1 return 404 GOAL_NOT_FOUND.
    assert_problem(
        app.clone(),
        get_req(&format!("/goals/{g1}"), fx.member.user_id, &fx.fid())?,
        StatusCode::NOT_FOUND,
        "GOAL_NOT_FOUND",
    )
    .await?;
    assert_problem(
        app.clone(),
        put_req(
            &format!("/goals/{g1}"),
            fx.member.user_id,
            &fx.fid(),
            &json!({
                "name": "After delete",
                "target_amount": { "amount": "1200.00", "currency": "EUR" },
            }),
        )?,
        StatusCode::NOT_FOUND,
        "GOAL_NOT_FOUND",
    )
    .await?;
    assert_problem(
        app.clone(),
        contribute_req(
            g1,
            fx.member.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "10.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
            }),
        )?,
        StatusCode::NOT_FOUND,
        "GOAL_NOT_FOUND",
    )
    .await?;
    assert_problem(
        app.clone(),
        delete_req(&format!("/goals/{g1}"), fx.member.user_id, &fx.fid())?,
        StatusCode::NOT_FOUND,
        "GOAL_NOT_FOUND",
    )
    .await?;

    // Cross-family isolation: other family's goal also 404 GOAL_NOT_FOUND.
    assert_problem(
        app,
        get_req(
            &format!("/goals/{g2}"),
            fx.other_owner.user_id,
            &fx.other_fid(),
        )?,
        StatusCode::NOT_FOUND,
        "GOAL_NOT_FOUND",
    )
    .await?;
    let _ = "SG-10";
    Ok(())
}
