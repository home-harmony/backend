//! Layer 2b Axum `oneshot()` tests of `recurring_service` authorization: the route policy table
//! plus the ledger right on the payment account for record and reverse.

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    Fixture, InMemoryWorld, SeedItem, TestActor, assert_problem, delete_req, get_req, post_req,
    put_req, record_body, record_req, reverse_req, send, send_json, spec_now,
};
use domain::shared_kernel::RecurringPaymentId;
use infrastructure::events::SpyPublisher;

struct Ctx {
    fx: Fixture,
    world: Arc<InMemoryWorld>,
    spy: Arc<SpyPublisher>,
}

impl Ctx {
    fn new() -> Result<Self> {
        let fx = Fixture::new()?;
        let world = Arc::new(fx.world());
        Ok(Self {
            fx,
            world,
            spy: Arc::new(SpyPublisher::new()),
        })
    }

    fn app(&self) -> Result<Router> {
        Ok(self.fx.app(&self.world, &self.spy, spec_now()?))
    }

    async fn seed(&self) -> Result<RecurringPaymentId> {
        self.world.seed(SeedItem::defaults(&self.fx)?).await
    }

    /// `Owner`, `M1` (owns `A`) and `M2` (does not own `A`).
    fn writers(&self) -> [&TestActor; 3] {
        [&self.fx.owner, &self.fx.member, &self.fx.member2]
    }

    /// `Child` and every `Guest`, including `Guest([ViewRecurring, RecordAnyTransaction])`.
    fn denied_writers(&self) -> [&TestActor; 4] {
        [
            &self.fx.child,
            &self.fx.guest_none,
            &self.fx.guest_view,
            &self.fx.guest_view_record_any,
        ]
    }

    async fn expect_403(&self, req: Result<Request<Body>>) -> Result<()> {
        assert_problem(
            self.app()?,
            req?,
            StatusCode::FORBIDDEN,
            "INSUFFICIENT_ROLE",
        )
        .await?;
        Ok(())
    }
}

fn create_body(fx: &Fixture) -> Value {
    json!({
        "name": "Electricity",
        "kind": "utility",
        "amount": { "amount": "450.00", "currency": "MDL" },
        "is_variable_amount": true,
        "frequency": "monthly",
        "frequency_config": { "due_day": 15 },
        "payment_account_id": fx.account.account_id,
        "category_id": fx.category.id(),
    })
}

fn put_body(fx: &Fixture) -> Value {
    let mut body = create_body(fx);
    body["is_active"] = json!(true);
    body
}

#[tokio::test]
async fn rc_32_read_routes_need_view_recurring() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let id = ctx.seed().await?;
    let uris = [
        "/recurring".to_owned(),
        format!("/recurring/{id}"),
        format!("/recurring/{id}/records"),
    ];
    let readers = [
        &fx.owner,
        &fx.member,
        &fx.member2,
        &fx.guest_view,
        &fx.guest_view_record_any,
    ];
    for uri in &uris {
        for reader in readers {
            let resp = send(ctx.app()?, get_req(uri, reader.user_id, &fx.fid())?).await?;
            assert_eq!(resp.status, StatusCode::OK, "{uri} {:?}", reader.role);
        }
        for denied in [&fx.child, &fx.guest_none] {
            ctx.expect_403(get_req(uri, denied.user_id, &fx.fid()))
                .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn rc_32_manage_routes_need_manage_recurring() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    for actor in ctx.writers() {
        let req = post_req("/recurring", actor.user_id, &fx.fid(), &create_body(fx))?;
        let (status, created) = send_json(ctx.app()?, req).await?;
        assert_eq!(status, StatusCode::CREATED, "{:?}: {created}", actor.role);
        let uri = format!("/recurring/{}", created["id"].as_str().unwrap_or_default());
        let req = put_req(&uri, actor.user_id, &fx.fid(), &put_body(fx))?;
        let resp = send(ctx.app()?, req).await?;
        assert_eq!(resp.status, StatusCode::OK, "{:?}", actor.role);
        let resp = send(ctx.app()?, delete_req(&uri, actor.user_id, &fx.fid())?).await?;
        assert_eq!(resp.status, StatusCode::NO_CONTENT, "{:?}", actor.role);
    }

    let id = ctx.seed().await?;
    let uri = format!("/recurring/{id}");
    let count = ctx.world.item_count().await;
    for actor in ctx.denied_writers() {
        let user = actor.user_id;
        ctx.expect_403(post_req("/recurring", user, &fx.fid(), &create_body(fx)))
            .await?;
        ctx.expect_403(put_req(&uri, user, &fx.fid(), &put_body(fx)))
            .await?;
        ctx.expect_403(delete_req(&uri, user, &fx.fid())).await?;
    }
    assert_eq!(ctx.world.item_count().await, count, "nothing created");
    let stored = ctx.world.item(id).await;
    assert!(stored.is_some_and(|item| item.deleted_at().is_none()));
    Ok(())
}

#[tokio::test]
async fn rc_32_record_and_reverse_need_manage_recurring_and_ledger_rights() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let body = record_body("450.00", "2026-12-14");
    for actor in ctx.writers() {
        let id = ctx.seed().await?;
        let req = record_req(id, actor.user_id, &fx.fid(), Uuid::new_v4(), &body)?;
        let (status, record) = send_json(ctx.app()?, req).await?;
        assert_eq!(status, StatusCode::CREATED, "{:?}: {record}", actor.role);
        let record_id = record["id"].as_str().unwrap_or_default();
        let req = reverse_req(id, record_id, actor.user_id, &fx.fid())?;
        let (status, reversed) = send_json(ctx.app()?, req).await?;
        assert_eq!(status, StatusCode::OK, "{:?}: {reversed}", actor.role);
    }

    let id = ctx.seed().await?;
    let req = record_req(id, fx.member.user_id, &fx.fid(), Uuid::new_v4(), &body)?;
    let (_, record) = send_json(ctx.app()?, req).await?;
    let record_id = record["id"].as_str().unwrap_or_default().to_owned();
    let events = ctx.spy.events().await.len();
    for actor in ctx.denied_writers() {
        let user = actor.user_id;
        ctx.expect_403(record_req(id, user, &fx.fid(), Uuid::new_v4(), &body))
            .await?;
        ctx.expect_403(reverse_req(id, &record_id, user, &fx.fid()))
            .await?;
    }
    assert_eq!(ctx.world.records_of(id).await.len(), 1, "no record");
    assert_eq!(ctx.spy.events().await.len(), events, "no event");
    Ok(())
}

#[tokio::test]
async fn rc_32_authorization_comes_before_the_item_check() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let mut deleted = SeedItem::defaults(fx)?;
    deleted.deleted_at = Some(spec_now()?);
    let id = ctx.world.seed(deleted).await?;
    let uri = format!("/recurring/{id}");
    let child = fx.child.user_id;
    ctx.expect_403(get_req(&uri, child, &fx.fid())).await?;
    ctx.expect_403(put_req(&uri, child, &fx.fid(), &put_body(fx)))
        .await?;
    ctx.expect_403(delete_req(&uri, child, &fx.fid())).await?;
    let body = record_body("450.00", "2026-12-14");
    ctx.expect_403(record_req(id, child, &fx.fid(), Uuid::new_v4(), &body))
        .await?;
    let missing = RecurringPaymentId::new_v4();
    ctx.expect_403(get_req(
        &format!("/recurring/{missing}/records"),
        child,
        &fx.fid(),
    ))
    .await
}
