//! Layer 2b Axum `oneshot()` tests of `planning_service` contributions, idempotency,
//! pagination, and reversals (`SG-11..24`).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    Fixture, SeedGoal, assert_problem, contribute_req, get_req, put_req, reverse_req, send_json,
    spec_now, utc,
};
use domain::planning::PlanningEvent;
use infrastructure::events::SpyPublisher;

#[tokio::test]
async fn sg_22_23_idempotent_replay_and_conflicts_across_cancel_and_reversal() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);

    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;
    let g2 = world.seed_goal(SeedGoal::g1(&fx)?).await?;
    let key = Uuid::new_v4();
    let base_body = json!({
        "amount": { "amount": "100.00", "currency": "EUR" },
        "contributed_date": "2026-12-14",
        "source_account_id": fx.a_eur.account_id,
        "note": "  bonus  ",
    });

    // First call -> 201 CREATED, emits GoalContributionRecorded, ledger_status = pending.
    let (s1, c1) = send_json(
        app.clone(),
        contribute_req(g1, fx.member.user_id, &fx.fid(), key, &base_body)?,
    )
    .await?;
    assert_eq!(s1, StatusCode::CREATED);
    assert_eq!(c1["ledger_status"], "pending");
    assert_eq!(c1["note"], "bonus");
    assert_eq!(spy.events().await.len(), 1);

    // Exact replay (a) -> 200 OK, zero extra events.
    let (s2, c2) = send_json(
        app.clone(),
        contribute_req(g1, fx.member.user_id, &fx.fid(), key, &base_body)?,
    )
    .await?;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(c1["id"], c2["id"]);
    assert_eq!(c1["created_at"], c2["created_at"]);
    assert_eq!(spy.events().await.len(), 1);

    // Mismatched amount (SG-23 (a)), missing note (b), different member (c), different goal (d) -> 409.
    let mut bad_amt = base_body.clone();
    bad_amt["amount"]["amount"] = json!("60.00");
    assert_problem(
        app.clone(),
        contribute_req(g1, fx.member.user_id, &fx.fid(), key, &bad_amt)?,
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await?;

    let mut no_note = base_body.clone();
    no_note.as_object_mut().expect("object").remove("note");
    assert_problem(
        app.clone(),
        contribute_req(g1, fx.member.user_id, &fx.fid(), key, &no_note)?,
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await?;

    assert_problem(
        app.clone(),
        contribute_req(g1, fx.owner.user_id, &fx.fid(), key, &base_body)?,
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await?;

    assert_problem(
        app.clone(),
        contribute_req(g2, fx.member.user_id, &fx.fid(), key, &base_body)?,
        StatusCode::CONFLICT,
        "IDEMPOTENCY_CONFLICT",
    )
    .await?;

    // Reverse, then replay (SG-22 (b)) -> 200 with reversed_at set.
    let c_id = c1["id"].as_str().expect("id").to_owned();
    let (rev_status, reversed) = send_json(
        app.clone(),
        reverse_req(g1, &c_id, fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(rev_status, StatusCode::OK);
    assert_ne!(reversed["reversed_at"], Value::Null);
    assert_eq!(spy.events().await.len(), 2);

    let (s3, c3) = send_json(
        app.clone(),
        contribute_req(g1, fx.member.user_id, &fx.fid(), key, &base_body)?,
    )
    .await?;
    assert_eq!(s3, StatusCode::OK);
    assert_eq!(c3["reversed_at"], reversed["reversed_at"]);
    assert_eq!(spy.events().await.len(), 2);

    // Cancel goal, then replay still returns 200 OK before status check (SG-22).
    let (cancel_status, _) = send_json(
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

    let (s4, c4) = send_json(
        app,
        contribute_req(g1, fx.member.user_id, &fx.fid(), key, &base_body)?,
    )
    .await?;
    assert_eq!(s4, StatusCode::OK);
    assert_eq!(c4["id"], c1["id"]);
    let _ = ("SG-22", "SG-23");
    Ok(())
}

#[tokio::test]
async fn sg_14_15_16_17_19_20_21_bookkeeping_pagination_reversal_and_reopen() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let mut clock_now = spec_now()?;
    let make_app = |t| fx.app(&world, &spy, t);

    let mut goal_seed = SeedGoal::g1(&fx)?;
    goal_seed.target_amount = common::pos_money("100.00", "EUR")?;
    let g1 = world.seed_goal(goal_seed).await?;

    // Blank note -> stored null; bookkeeping-only (no source_account_id) -> not_applicable (SG-15, SG-17).
    let (s1, c1) = send_json(
        make_app(clock_now),
        contribute_req(
            g1,
            fx.member.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "60.00", "currency": "EUR" },
                "contributed_date": "2026-12-10",
                "note": "   ",
            }),
        )?,
    )
    .await?;
    assert_eq!(s1, StatusCode::CREATED);
    assert_eq!(c1["note"], Value::Null);
    assert_eq!(c1["ledger_status"], "not_applicable");

    // Second contribution reaches target 100.00 -> goal becomes achieved.
    clock_now = utc(2026, 12, 14, 10, 5)?;
    let (s2, c2) = send_json(
        make_app(clock_now),
        contribute_req(
            g1,
            fx.member.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "40.00", "currency": "EUR" },
                "contributed_date": "2026-12-09",
                "source_account_id": fx.a_eur.account_id,
            }),
        )?,
    )
    .await?;
    assert_eq!(s2, StatusCode::CREATED);
    assert_eq!(c2["ledger_status"], "pending");

    let (_, g_after) = send_json(
        make_app(clock_now),
        get_req(&format!("/goals/{g1}"), fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(g_after["status"], "achieved");

    // Keyset pagination (limit=1 -> cursor -> page 2).
    let (p1_s, p1) = send_json(
        make_app(clock_now),
        get_req(
            &format!("/goals/{g1}/contributions?limit=1"),
            fx.member.user_id,
            &fx.fid(),
        )?,
    )
    .await?;
    assert_eq!(p1_s, StatusCode::OK);
    assert_eq!(p1["has_more"], true);
    assert_eq!(p1["items"].as_array().map(Vec::len), Some(1));
    let cursor = p1["next_cursor"].as_str().expect("next_cursor");
    let (p2_s, p2) = send_json(
        make_app(clock_now),
        get_req(
            &format!("/goals/{g1}/contributions?limit=1&cursor={cursor}"),
            fx.member.user_id,
            &fx.fid(),
        )?,
    )
    .await?;
    assert_eq!(p2_s, StatusCode::OK);
    assert_eq!(p2["has_more"], false);
    assert_eq!(p2["items"][0]["id"], c1["id"]);

    // Trying to reverse c1 while c2 is latest non-reversed fails with 409.
    let c1_id = c1["id"].as_str().expect("c1 id");
    let c2_id = c2["id"].as_str().expect("c2 id");
    assert_problem(
        make_app(clock_now),
        reverse_req(g1, c1_id, fx.member.user_id, &fx.fid())?,
        StatusCode::CONFLICT,
        "GOAL_CONTRIBUTION_NOT_REVERSIBLE",
    )
    .await?;

    // Reversing c2 reopens achieved -> in_progress and emits GoalContributionReversed with accounts.
    let (rev_s, _) = send_json(
        make_app(clock_now),
        reverse_req(g1, c2_id, fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(rev_s, StatusCode::OK);
    assert!(matches!(
        spy.events().await.last(),
        Some(domain::events::DomainEvent::Planning(
            PlanningEvent::GoalContributionReversed {
                source_account_id: Some(_),
                destination_account_id: Some(_),
                ..
            }
        ))
    ));
    let (_, g_reopened) = send_json(
        make_app(clock_now),
        get_req(&format!("/goals/{g1}"), fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(g_reopened["status"], "in_progress");

    // Soft-deleting the goal's linked account refuses even source=None contributions (SG-14 (g)).
    world
        .mark_account_deleted(fx.family_id, fx.g_eur.account_id)
        .await;
    assert_problem(
        make_app(clock_now),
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
        StatusCode::GONE,
        "ACCOUNT_DELETED",
    )
    .await?;
    Ok(())
}
