//! Layer 2b Axum `oneshot()` tests of `planning_service` 4-role RBAC matrix (`SG-30..33`).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    Fixture, SeedGoal, assert_problem, contribute_req, delete_req, get_req, post_req, put_req,
    reverse_req, send, send_json, spec_now,
};
use infrastructure::events::SpyPublisher;

fn valid_goal_body(fx: &Fixture) -> Value {
    json!({
        "name": "Reserve",
        "target_amount": { "amount": "500.00", "currency": "EUR" },
        "linked_account_id": fx.g_eur.account_id,
    })
}

#[tokio::test]
async fn sg_30_read_routes_require_view_goals() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);
    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;

    let uris = [
        "/goals".to_owned(),
        format!("/goals/{g1}"),
        format!("/goals/{g1}/contributions"),
    ];
    let allowed = [&fx.owner, &fx.member, &fx.child, &fx.guest_view];
    for uri in &uris {
        for actor in allowed {
            let resp = send(app.clone(), get_req(uri, actor.user_id, &fx.fid())?).await?;
            assert_eq!(resp.status, StatusCode::OK, "{uri} {:?}", actor.role);
        }
        assert_problem(
            app.clone(),
            get_req(uri, fx.guest_none.user_id, &fx.fid())?,
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await?;
    }
    let _ = "SG-30";
    Ok(())
}

#[tokio::test]
async fn sg_31_manage_goal_routes_forbid_child_and_every_guest() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);
    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;

    for actor in [&fx.owner, &fx.member] {
        let resp = send(
            app.clone(),
            post_req("/goals", actor.user_id, &fx.fid(), &valid_goal_body(&fx))?,
        )
        .await?;
        assert_eq!(resp.status, StatusCode::CREATED);
    }

    // Even with an invalid body, Child and Guest([all grantable]) get 403 before validation.
    let invalid_body = json!({
        "name": "",
        "target_amount": { "amount": "-1.00", "currency": "EUR" },
    });
    for denied in [
        &fx.child,
        &fx.guest_view,
        &fx.guest_none,
        &fx.guest_all_grantable,
    ] {
        assert_problem(
            app.clone(),
            post_req("/goals", denied.user_id, &fx.fid(), &invalid_body)?,
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await?;
        assert_problem(
            app.clone(),
            put_req(
                &format!("/goals/{g1}"),
                denied.user_id,
                &fx.fid(),
                &valid_goal_body(&fx),
            )?,
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await?;
        assert_problem(
            app.clone(),
            delete_req(&format!("/goals/{g1}"), denied.user_id, &fx.fid())?,
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await?;
    }

    let del = send(
        app,
        delete_req(&format!("/goals/{g1}"), fx.owner.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(del.status, StatusCode::NO_CONTENT);
    let _ = "SG-31";
    Ok(())
}

#[tokio::test]
async fn sg_32_33_contribute_and_reverse_enforce_child_own_account_policy() -> Result<()> {
    let fx = Fixture::new()?;
    let world = Arc::new(fx.world());
    let spy = Arc::new(SpyPublisher::new());
    let app = fx.app(&world, &spy, spec_now()?);
    let g1 = world.seed_goal(SeedGoal::g1(&fx)?).await?;

    // Guest never has ContributeToGoal.
    assert_problem(
        app.clone(),
        contribute_req(
            g1,
            fx.guest_all_grantable.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "10.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
            }),
        )?,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;

    // Child can contribute without source or from own account, never from Member's A_EUR.
    let (s_none, _) = send_json(
        app.clone(),
        contribute_req(
            g1,
            fx.child.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "10.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
            }),
        )?,
    )
    .await?;
    assert_eq!(s_none, StatusCode::CREATED);

    let (s_own, c_own) = send_json(
        app.clone(),
        contribute_req(
            g1,
            fx.child.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "15.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
                "source_account_id": fx.c_eur.account_id,
            }),
        )?,
    )
    .await?;
    assert_eq!(s_own, StatusCode::CREATED);

    assert_problem(
        app.clone(),
        contribute_req(
            g1,
            fx.child.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "15.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
                "source_account_id": fx.a_eur.account_id,
            }),
        )?,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;

    // Member records from A_EUR -> Child cannot reverse it, Member can.
    let (s_mem, c_mem) = send_json(
        app.clone(),
        contribute_req(
            g1,
            fx.member.user_id,
            &fx.fid(),
            Uuid::new_v4(),
            &json!({
                "amount": { "amount": "20.00", "currency": "EUR" },
                "contributed_date": "2026-12-14",
                "source_account_id": fx.a_eur.account_id,
            }),
        )?,
    )
    .await?;
    assert_eq!(s_mem, StatusCode::CREATED);
    let c_mem_id = c_mem["id"].as_str().expect("c_mem id");
    let c_own_id = c_own["id"].as_str().expect("c_own id");

    assert_problem(
        app.clone(),
        reverse_req(g1, c_mem_id, fx.child.user_id, &fx.fid())?,
        StatusCode::FORBIDDEN,
        "INSUFFICIENT_ROLE",
    )
    .await?;

    let (rev_mem_s, _) = send_json(
        app.clone(),
        reverse_req(g1, c_mem_id, fx.member.user_id, &fx.fid())?,
    )
    .await?;
    assert_eq!(rev_mem_s, StatusCode::OK);

    // Child can reverse own contribution (which is now latest non-reversed).
    let (rev_child_s, _) =
        send_json(app, reverse_req(g1, c_own_id, fx.child.user_id, &fx.fid())?).await?;
    assert_eq!(rev_child_s, StatusCode::OK);
    Ok(())
}
