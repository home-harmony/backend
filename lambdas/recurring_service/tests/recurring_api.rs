//! Layer 2b Axum `oneshot()` tests of the recurring payment registry
//! (`GET/POST /recurring`, `GET/PUT/DELETE /recurring/{id}`).

mod common;

use std::sync::Arc;

use anyhow::Result;
use axum::{
    Router,
    http::{Method, StatusCode},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    Fixture, InMemoryWorld, SeedItem, account, assert_problem, assert_security_headers, category,
    date, delete_req, get_req, irregular, monthly, post_req, put_req, raw_request, send, send_json,
    spec_now, utc,
};
use domain::{
    ledger::CategoryKind,
    recurring::{RecurringKind, Schedule},
    shared_kernel::{LoanId, RecurringPaymentId},
};
use infrastructure::events::SpyPublisher;

struct Ctx {
    fx: Fixture,
    world: Arc<InMemoryWorld>,
    spy: Arc<SpyPublisher>,
    now: DateTime<Utc>,
}

impl Ctx {
    fn new() -> Result<Self> {
        let fx = Fixture::new()?;
        let world = Arc::new(fx.world());
        Ok(Self {
            fx,
            world,
            spy: Arc::new(SpyPublisher::new()),
            now: spec_now()?,
        })
    }

    fn app(&self) -> Router {
        self.app_at(self.now)
    }

    fn app_at(&self, now: DateTime<Utc>) -> Router {
        self.fx.app(&self.world, &self.spy, now)
    }

    /// `POST /recurring` as `M1`.
    async fn create(&self, body: &Value) -> Result<(StatusCode, Value)> {
        self.create_at(body, self.now).await
    }

    async fn create_at(&self, body: &Value, now: DateTime<Utc>) -> Result<(StatusCode, Value)> {
        send_json(
            self.app_at(now),
            post_req("/recurring", self.fx.member.user_id, &self.fx.fid(), body)?,
        )
        .await
    }

    /// `POST /recurring` must fail with `status` / `code` and store nothing.
    async fn assert_create_problem(
        &self,
        body: &Value,
        status: StatusCode,
        code: &str,
    ) -> Result<()> {
        let before = self.world.item_count().await;
        assert_problem(
            self.app(),
            post_req("/recurring", self.fx.member.user_id, &self.fx.fid(), body)?,
            status,
            code,
        )
        .await?;
        anyhow::ensure!(self.world.item_count().await == before, "nothing created");
        Ok(())
    }

    async fn get_item(&self, id: &str) -> Result<(StatusCode, Value)> {
        send_json(
            self.app(),
            get_req(
                &format!("/recurring/{id}"),
                self.fx.member.user_id,
                &self.fx.fid(),
            )?,
        )
        .await
    }

    async fn put_at(
        &self,
        id: &str,
        body: &Value,
        now: DateTime<Utc>,
    ) -> Result<(StatusCode, Value)> {
        send_json(
            self.app_at(now),
            put_req(
                &format!("/recurring/{id}"),
                self.fx.member.user_id,
                &self.fx.fid(),
                body,
            )?,
        )
        .await
    }

    async fn list(&self, query: &str) -> Result<(StatusCode, Value)> {
        send_json(
            self.app(),
            get_req(
                &format!("/recurring{query}"),
                self.fx.member.user_id,
                &self.fx.fid(),
            )?,
        )
        .await
    }
}

/// The `RC-16` body: Electricity, 450.00 MDL, monthly on the 15th, account `A`, category `C`.
fn electricity(fx: &Fixture) -> Value {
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

fn with(mut body: Value, field: &str, value: Value) -> Value {
    body[field] = value;
    body
}

fn without(mut body: Value, field: &str) -> Value {
    if let Some(object) = body.as_object_mut() {
        object.remove(field);
    }
    body
}

fn schedule_of(body: Value, frequency: &str, config: Value) -> Value {
    with(
        with(body, "frequency", json!(frequency)),
        "frequency_config",
        config,
    )
}

/// A `PUT` body equal to `electricity` plus `is_active`.
fn put_body(fx: &Fixture, is_active: bool) -> Value {
    with(electricity(fx), "is_active", json!(is_active))
}

fn ids(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn id_of(body: &Value) -> String {
    body["id"].as_str().unwrap_or_default().to_owned()
}

// ─── Create and read ───────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_16_post_returns_exact_response_and_get_returns_the_same_body() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let resp = send(
        ctx.app(),
        post_req("/recurring", fx.member.user_id, &fx.fid(), &electricity(fx))?,
    )
    .await?;
    assert_eq!(resp.status, StatusCode::CREATED);
    assert_security_headers(&resp.headers)?;
    let created: Value = serde_json::from_slice(&resp.body)?;
    let id = id_of(&created);
    assert_eq!(Uuid::parse_str(&id)?.get_version_num(), 4);
    assert_eq!(
        created,
        json!({
            "id": id,
            "family_id": fx.family_id,
            "name": "Electricity",
            "kind": "utility",
            "amount": { "amount": "450.00", "currency": "MDL" },
            "is_variable_amount": true,
            "frequency": "monthly",
            "frequency_config": { "due_day": 15 },
            "next_due_date": "2026-12-15",
            "monthly_share": { "amount": "450.00", "currency": "MDL" },
            "payment_account_id": fx.account.account_id,
            "category_id": fx.category.id(),
            "linked_loan_id": null,
            "is_active": true,
            "notes": null,
            "created_at": "2026-12-14T10:00:00Z",
            "deleted_at": null,
        })
    );
    // Registration emits no event (`RC-01`).
    assert!(ctx.spy.events().await.is_empty());

    let (status, fetched) = ctx.get_item(&id).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched, created);
    Ok(())
}

#[tokio::test]
async fn rc_16_annual_last_day_config_round_trips_with_share_and_due_date() -> Result<()> {
    let ctx = Ctx::new()?;
    let body = schedule_of(
        electricity(&ctx.fx),
        "annual",
        json!({ "due_day": "last", "anchor_month": 2 }),
    );
    let (status, created) = ctx.create(&body).await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["frequency_config"],
        json!({ "due_day": "last", "anchor_month": 2 })
    );
    assert_eq!(created["next_due_date"], "2027-02-28");
    assert_eq!(
        created["monthly_share"],
        json!({ "amount": "37.50", "currency": "MDL" })
    );
    let (_, fetched) = ctx.get_item(&id_of(&created)).await?;
    assert_eq!(fetched, created);
    Ok(())
}

#[tokio::test]
async fn rc_16_unknown_field_is_invalid_json_and_stores_nothing() -> Result<()> {
    let ctx = Ctx::new()?;
    let body = with(electricity(&ctx.fx), "currency_code", json!("MDL"));
    ctx.assert_create_problem(&body, StatusCode::BAD_REQUEST, "INVALID_JSON")
        .await?;
    assert_eq!(ctx.world.item_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn rc_16_malformed_bodies_are_invalid_json() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let bodies = [
        "{not json".to_owned(),
        without(electricity(fx), "name").to_string(),
        with(electricity(fx), "kind", json!("gym")).to_string(),
        with(electricity(fx), "payment_account_id", json!("nope")).to_string(),
        with(
            electricity(fx),
            "amount",
            json!({ "amount": "1.00", "currency": "MDL", "extra": 1 }),
        )
        .to_string(),
    ];
    for body in bodies {
        assert_problem(
            ctx.app(),
            raw_request(
                Method::POST,
                "/recurring",
                fx.member.user_id,
                &fx.fid(),
                Some(&body),
            )?,
            StatusCode::BAD_REQUEST,
            "INVALID_JSON",
        )
        .await?;
    }
    assert_eq!(ctx.world.item_count().await, 0);
    Ok(())
}

#[tokio::test]
async fn rc_01_registered_item_is_active_unlinked_and_due_from_today() -> Result<()> {
    let ctx = Ctx::new()?;
    let (status, created) = ctx.create(&electricity(&ctx.fx)).await?;
    assert_eq!(status, StatusCode::CREATED);
    let stored = ctx
        .world
        .item(id_of(&created).parse()?)
        .await
        .ok_or_else(|| anyhow::anyhow!("item not stored"))?;
    assert_eq!(stored.family_id(), ctx.fx.family_id);
    assert_eq!(stored.payment_account_id(), ctx.fx.account.account_id);
    assert_eq!(stored.category_id(), ctx.fx.category.id());
    assert!(stored.linked_loan_id().is_none());
    assert!(stored.is_active());
    assert_eq!(stored.next_due_date(), Some(date(2026, 12, 15)?));
    assert_eq!(stored.created_at(), spec_now()?);
    assert!(stored.deleted_at().is_none());
    Ok(())
}

// ─── Field validation ──────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_02_name_and_notes_are_trimmed_and_bounded_over_http() -> Result<()> {
    let ctx = Ctx::new()?;
    let base = electricity(&ctx.fx);

    let (status, gas) = ctx
        .create(&with(base.clone(), "name", json!("  Gas  ")))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(gas["name"], "Gas");
    let (status, _) = ctx
        .create(&with(base.clone(), "name", json!("a".repeat(200))))
        .await?;
    assert_eq!(status, StatusCode::CREATED);

    for bad in [json!(""), json!("   "), json!("a".repeat(201))] {
        ctx.assert_create_problem(
            &with(base.clone(), "name", bad),
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_RECURRING_NAME",
        )
        .await?;
    }

    let (status, noted) = ctx
        .create(&with(base.clone(), "notes", json!("  meter 4411  ")))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(noted["notes"], "meter 4411");
    let (status, blank) = ctx
        .create(&with(base.clone(), "notes", json!("   ")))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(blank["notes"], Value::Null);
    let (status, _) = ctx
        .create(&with(base.clone(), "notes", json!("n".repeat(1000))))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    ctx.assert_create_problem(
        &with(base, "notes", json!("n".repeat(1001))),
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_RECURRING_NOTES",
    )
    .await
}

#[tokio::test]
async fn rc_02_update_validates_name_and_notes_the_same_way() -> Result<()> {
    let ctx = Ctx::new()?;
    let (_, created) = ctx.create(&electricity(&ctx.fx)).await?;
    let id = id_of(&created);
    let base = put_body(&ctx.fx, true);
    let (status, body) = ctx
        .put_at(&id, &with(base.clone(), "name", json!("   ")), ctx.now)
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "INVALID_RECURRING_NAME");
    let (status, body) = ctx
        .put_at(&id, &with(base, "notes", json!("n".repeat(1001))), ctx.now)
        .await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "INVALID_RECURRING_NOTES");
    let (_, fetched) = ctx.get_item(&id).await?;
    assert_eq!(fetched, created, "item unchanged after rejected updates");
    Ok(())
}

#[tokio::test]
async fn rc_03_non_positive_amount_is_422_over_http() -> Result<()> {
    let ctx = Ctx::new()?;
    let base = electricity(&ctx.fx);
    let (status, small) = ctx
        .create(&with(
            base.clone(),
            "amount",
            json!({ "amount": "0.01", "currency": "MDL" }),
        ))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(small["amount"]["amount"], "0.01");
    for amount in ["0.00", "-10.00"] {
        ctx.assert_create_problem(
            &with(
                base.clone(),
                "amount",
                json!({ "amount": amount, "currency": "MDL" }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
            "NON_POSITIVE_AMOUNT",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn rc_04_payment_account_must_be_the_familys_live_account_in_the_item_currency() -> Result<()>
{
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let a2 = account(fx.other_owner.member_id, "MDL", false)?;
    ctx.world.add_account(fx.other_family_id, a2.clone()).await;
    let a3 = account(fx.member.member_id, "MDL", true)?;
    ctx.world.add_account(fx.family_id, a3.clone()).await;
    let a4 = account(fx.member.member_id, "EUR", false)?;
    ctx.world.add_account(fx.family_id, a4.clone()).await;

    let base = electricity(fx);
    let cases = [
        (a2.account_id, StatusCode::NOT_FOUND, "ACCOUNT_NOT_FOUND"),
        (a3.account_id, StatusCode::GONE, "ACCOUNT_DELETED"),
        (
            a4.account_id,
            StatusCode::UNPROCESSABLE_ENTITY,
            "CURRENCY_MISMATCH",
        ),
    ];
    for (account_id, status, code) in cases {
        ctx.assert_create_problem(
            &with(base.clone(), "payment_account_id", json!(account_id)),
            status,
            code,
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn rc_05_category_must_be_a_visible_live_expense_category() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let c2 = category(
        Some(fx.other_family_id),
        "Theirs",
        CategoryKind::Expense,
        false,
    )?;
    let c3 = category(Some(fx.family_id), "Old", CategoryKind::Expense, true)?;
    let c4 = category(None, "Salary", CategoryKind::Income, false)?;
    let c5 = category(Some(fx.family_id), "Garden", CategoryKind::Expense, false)?;
    for c in [&c2, &c3, &c4, &c5] {
        ctx.world.add_category(c.clone()).await;
    }
    let base = electricity(fx);
    let cases = [
        (c2.id(), StatusCode::NOT_FOUND, "CATEGORY_NOT_FOUND"),
        (c3.id(), StatusCode::GONE, "CATEGORY_DELETED"),
        (
            c4.id(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CATEGORY_KIND_MISMATCH",
        ),
    ];
    for (category_id, status, code) in cases {
        ctx.assert_create_problem(
            &with(base.clone(), "category_id", json!(category_id)),
            status,
            code,
        )
        .await?;
    }
    let (status, created) = ctx
        .create(&with(base, "category_id", json!(c5.id())))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["category_id"], json!(c5.id()));
    Ok(())
}

// ─── Schedule ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_06_schedule_shapes_are_validated_over_http() -> Result<()> {
    let ctx = Ctx::new()?;
    let base = electricity(&ctx.fx);
    let s = |frequency: &str, config: Value| schedule_of(base.clone(), frequency, config);
    let valid = [
        s("monthly", json!({ "due_day": 1 })),
        s("monthly", json!({ "due_day": 28 })),
        s("monthly", json!({ "due_day": "last" })),
        s("quarterly", json!({ "due_day": 10, "anchor_month": 1 })),
        s("annual", json!({ "due_day": "last", "anchor_month": 12 })),
        without(
            with(base.clone(), "frequency", json!("irregular")),
            "frequency_config",
        ),
        s("irregular", Value::Null),
    ];
    for body in &valid {
        let (status, created) = ctx.create(body).await?;
        assert_eq!(status, StatusCode::CREATED, "body={body} resp={created}");
        assert_eq!(created["frequency_config"], body["frequency_config"]);
    }
    let invalid = [
        s("monthly", json!({ "due_day": 0 })),
        s("monthly", json!({ "due_day": 29 })),
        s("monthly", json!({ "due_day": 31 })),
        s("monthly", json!({ "due_day": "first" })),
        s("monthly", json!({ "due_day": 15, "anchor_month": 3 })),
        s("quarterly", json!({ "due_day": 15 })),
        s("annual", json!({ "due_day": 15, "anchor_month": 0 })),
        s("annual", json!({ "due_day": 15, "anchor_month": 13 })),
        without(base.clone(), "frequency_config"),
        s("irregular", json!({ "due_day": 15 })),
        s("irregular", json!({})),
    ];
    for body in &invalid {
        ctx.assert_create_problem(
            body,
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_RECURRING_SCHEDULE",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn rc_06_unknown_frequency_is_an_invalid_schedule() -> Result<()> {
    let ctx = Ctx::new()?;
    let body = with(electricity(&ctx.fx), "frequency", json!("weekly"));
    ctx.assert_create_problem(
        &body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "INVALID_RECURRING_SCHEDULE",
    )
    .await
}

#[tokio::test]
async fn rc_07_next_due_date_is_computed_from_today_over_http() -> Result<()> {
    let ctx = Ctx::new()?;
    let base = electricity(&ctx.fx);
    let cases = [
        (
            utc(2026, 12, 14, 10, 0)?,
            "monthly",
            json!({ "due_day": 15 }),
            json!("2026-12-15"),
        ),
        (
            utc(2026, 12, 15, 10, 0)?,
            "monthly",
            json!({ "due_day": 15 }),
            json!("2026-12-15"),
        ),
        (
            utc(2026, 12, 16, 10, 0)?,
            "monthly",
            json!({ "due_day": 15 }),
            json!("2027-01-15"),
        ),
        (
            utc(2026, 12, 14, 10, 0)?,
            "monthly",
            json!({ "due_day": "last" }),
            json!("2026-12-31"),
        ),
        (
            utc(2028, 2, 1, 10, 0)?,
            "monthly",
            json!({ "due_day": "last" }),
            json!("2028-02-29"),
        ),
        (
            utc(2026, 12, 14, 10, 0)?,
            "quarterly",
            json!({ "due_day": 10, "anchor_month": 2 }),
            json!("2027-02-10"),
        ),
        (
            utc(2026, 12, 14, 10, 0)?,
            "quarterly",
            json!({ "due_day": 20, "anchor_month": 12 }),
            json!("2026-12-20"),
        ),
        (
            utc(2026, 12, 14, 10, 0)?,
            "annual",
            json!({ "due_day": 1, "anchor_month": 3 }),
            json!("2027-03-01"),
        ),
        (
            utc(2026, 12, 14, 10, 0)?,
            "irregular",
            Value::Null,
            Value::Null,
        ),
    ];
    for (now, frequency, config, expected) in cases {
        let body = schedule_of(base.clone(), frequency, config);
        let (status, created) = ctx.create_at(&body, now).await?;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["next_due_date"], expected, "now={now} body={body}");
    }
    Ok(())
}

#[tokio::test]
async fn rc_09_response_monthly_share_is_prorated_and_rounded_half_even() -> Result<()> {
    let ctx = Ctx::new()?;
    let base = electricity(&ctx.fx);
    let quarterly = json!({ "due_day": 10, "anchor_month": 1 });
    let annual = json!({ "due_day": 1, "anchor_month": 3 });
    let cases = [
        ("monthly", json!({ "due_day": 15 }), "450.00", "450.00"),
        ("quarterly", quarterly.clone(), "100.00", "33.33"),
        ("quarterly", quarterly.clone(), "100.01", "33.34"),
        ("quarterly", quarterly, "0.225", "0.08"),
        ("annual", annual.clone(), "0.30", "0.02"),
        ("annual", annual, "0.42", "0.04"),
        ("irregular", Value::Null, "500.00", "0.00"),
    ];
    for (frequency, config, amount, share) in cases {
        let body = with(
            schedule_of(base.clone(), frequency, config),
            "amount",
            json!({ "amount": amount, "currency": "MDL" }),
        );
        let (status, created) = ctx.create(&body).await?;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            created["monthly_share"],
            json!({ "amount": share, "currency": "MDL" }),
            "{frequency} {amount}"
        );
    }

    // (i): independent of `is_active`.
    let (_, created) = ctx.create(&base).await?;
    let (status, updated) = ctx
        .put_at(&id_of(&created), &put_body(&ctx.fx, false), ctx.now)
        .await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["is_active"], false);
    assert_eq!(
        updated["monthly_share"],
        json!({ "amount": "450.00", "currency": "MDL" })
    );
    Ok(())
}

// ─── Update ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_10_put_replaces_editable_fields_and_keeps_currency_fixed() -> Result<()> {
    let ctx = Ctx::new()?;
    let (_, created) = ctx.create(&electricity(&ctx.fx)).await?;
    let id = id_of(&created);
    let mut body = put_body(&ctx.fx, false);
    body["name"] = json!("Electricity (flat)");
    body["amount"] = json!({ "amount": "480.00", "currency": "MDL" });
    body["is_variable_amount"] = json!(false);
    body["kind"] = json!("rent");
    body["notes"] = json!("contract 12/2026");
    let later = utc(2026, 12, 20, 8, 0)?;
    let (status, updated) = ctx.put_at(&id, &body, later).await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Electricity (flat)");
    assert_eq!(
        updated["amount"],
        json!({ "amount": "480.00", "currency": "MDL" })
    );
    assert_eq!(updated["is_variable_amount"], false);
    assert_eq!(updated["kind"], "rent");
    assert_eq!(updated["notes"], "contract 12/2026");
    assert_eq!(updated["is_active"], false);
    for unchanged in ["id", "family_id", "created_at", "next_due_date"] {
        assert_eq!(updated[unchanged], created[unchanged], "{unchanged}");
    }
    assert!(ctx.spy.events().await.is_empty(), "update emits no event");

    let eur = with(
        put_body(&ctx.fx, false),
        "amount",
        json!({ "amount": "480.00", "currency": "EUR" }),
    );
    let (status, problem) = ctx.put_at(&id, &eur, later).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem["code"], "CURRENCY_MISMATCH");
    let (_, fetched) = ctx.get_item(&id).await?;
    assert_eq!(fetched, updated, "item unchanged after the rejected update");
    Ok(())
}

#[tokio::test]
async fn rc_11_schedule_change_and_reactivation_recompute_next_due_date() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let seed = |is_active: bool| -> Result<SeedItem> {
        let mut item = SeedItem::defaults(fx)?;
        item.next_due_date = Some(date(2027, 1, 15)?);
        item.is_active = is_active;
        Ok(item)
    };

    // (a) schedule unchanged.
    let id = ctx.world.seed(seed(true)?).await?.to_string();
    let body = with(put_body(fx, true), "name", json!("Power"));
    let (status, updated) = ctx.put_at(&id, &body, ctx.now).await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["next_due_date"], "2027-01-15");

    // (b), (c), (d) a changed schedule recomputes from today.
    let cases = [
        ("monthly", json!({ "due_day": 5 }), json!("2027-01-05")),
        (
            "quarterly",
            json!({ "due_day": 10, "anchor_month": 2 }),
            json!("2027-02-10"),
        ),
        ("irregular", Value::Null, Value::Null),
    ];
    for (frequency, config, expected) in cases {
        let id = ctx.world.seed(seed(true)?).await?.to_string();
        let body = schedule_of(put_body(fx, true), frequency, config);
        let (status, updated) = ctx.put_at(&id, &body, ctx.now).await?;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["next_due_date"], expected, "{frequency}");
        if frequency == "irregular" {
            assert_eq!(updated["frequency_config"], Value::Null);
        }
    }

    // (e) reactivation recomputes from today.
    let id = ctx.world.seed(seed(false)?).await?.to_string();
    let (status, updated) = ctx
        .put_at(&id, &put_body(fx, true), utc(2027, 3, 2, 8, 0)?)
        .await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["is_active"], true);
    assert_eq!(updated["next_due_date"], "2027-03-15");
    Ok(())
}

#[tokio::test]
async fn rc_12_references_are_validated_only_when_they_change() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let id = ctx.world.seed(SeedItem::defaults(fx)?).await?.to_string();
    ctx.world.delete_account(fx.account.account_id).await;
    ctx.world.delete_category(fx.category.id()).await;

    let renamed = with(put_body(fx, true), "name", json!("Power"));
    let (status, updated) = ctx.put_at(&id, &renamed, ctx.now).await?;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Power");

    let c3 = category(Some(fx.family_id), "Old", CategoryKind::Expense, true)?;
    let income = category(None, "Salary", CategoryKind::Income, false)?;
    let a2 = account(fx.other_owner.member_id, "MDL", false)?;
    ctx.world.add_category(c3.clone()).await;
    ctx.world.add_category(income.clone()).await;
    ctx.world.add_account(fx.other_family_id, a2.clone()).await;

    let cases = [
        (
            "category_id",
            json!(c3.id()),
            StatusCode::GONE,
            "CATEGORY_DELETED",
        ),
        (
            "payment_account_id",
            json!(a2.account_id),
            StatusCode::NOT_FOUND,
            "ACCOUNT_NOT_FOUND",
        ),
        (
            "category_id",
            json!(income.id()),
            StatusCode::UNPROCESSABLE_ENTITY,
            "CATEGORY_KIND_MISMATCH",
        ),
    ];
    for (field, value, status, code) in cases {
        let body = with(renamed.clone(), field, value);
        let (got, problem) = ctx.put_at(&id, &body, ctx.now).await?;
        assert_eq!(got, status, "{problem}");
        assert_eq!(problem["code"], code);
    }
    let (_, fetched) = ctx.get_item(&id).await?;
    assert_eq!(fetched, updated, "item unchanged on error");
    Ok(())
}

// ─── Delete ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_13_delete_is_204_then_every_item_route_is_404() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let (_, created) = ctx.create(&electricity(fx)).await?;
    let id = id_of(&created);
    let uri = format!("/recurring/{id}");
    let user = fx.member.user_id;

    let resp = send(ctx.app(), delete_req(&uri, user, &fx.fid())?).await?;
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    assert!(resp.body.is_empty());
    let stored = ctx
        .world
        .item(id.parse()?)
        .await
        .ok_or_else(|| anyhow::anyhow!("item vanished"))?;
    assert_eq!(stored.deleted_at(), Some(ctx.now));
    assert!(stored.is_active(), "is_active unchanged");
    assert!(ctx.spy.events().await.is_empty(), "delete emits no event");

    let not_found = StatusCode::NOT_FOUND;
    let code = "RECURRING_PAYMENT_NOT_FOUND";
    let put = put_req(&uri, user, &fx.fid(), &put_body(fx, true))?;
    for req in [
        get_req(&uri, user, &fx.fid())?,
        put,
        delete_req(&uri, user, &fx.fid())?,
    ] {
        assert_problem(ctx.app(), req, not_found, code).await?;
    }
    let (_, list) = ctx.list("?include_inactive=true").await?;
    assert!(ids(&list).is_empty(), "soft-deleted is never listed");
    Ok(())
}

#[tokio::test]
async fn rc_13_unknown_or_other_family_item_is_404_and_malformed_id_is_400() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let mut theirs = SeedItem::defaults(fx)?;
    theirs.family_id = fx.other_family_id;
    let their_id = ctx.world.seed(theirs).await?;
    for id in [Uuid::new_v4().to_string(), their_id.to_string()] {
        assert_problem(
            ctx.app(),
            get_req(&format!("/recurring/{id}"), fx.member.user_id, &fx.fid())?,
            StatusCode::NOT_FOUND,
            "RECURRING_PAYMENT_NOT_FOUND",
        )
        .await?;
    }
    assert_problem(
        ctx.app(),
        get_req("/recurring/not-a-uuid", fx.member.user_id, &fx.fid())?,
        StatusCode::BAD_REQUEST,
        "INVALID_RECURRING_PAYMENT_ID",
    )
    .await?;
    Ok(())
}

// ─── List ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_15_list_orders_filters_and_never_leaks_other_families() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let l1 = LoanId::new_v4();
    let l2 = LoanId::new_v4();
    let insurance = |name: &'static str, due, is_active: bool, deleted| -> Result<SeedItem> {
        let mut item = SeedItem::defaults(fx)?;
        item.name = name;
        item.kind = RecurringKind::Insurance;
        item.linked_loan_id = Some(l1);
        item.next_due_date = due;
        item.is_active = is_active;
        item.deleted_at = deleted;
        Ok(item)
    };
    let plain = |name: &'static str, due, schedule: Schedule| -> Result<SeedItem> {
        let mut item = SeedItem::defaults(fx)?;
        item.name = name;
        item.next_due_date = due;
        item.schedule = schedule;
        Ok(item)
    };
    let world = &ctx.world;
    let r1 = world
        .seed(plain("Water", Some(date(2027, 1, 5)?), monthly(5)?)?)
        .await?;
    let r2 = world
        .seed(insurance(
            "Home insurance",
            Some(date(2026, 12, 20)?),
            true,
            None,
        )?)
        .await?;
    let r3 = world.seed(plain("Car repair", None, irregular()?)?).await?;
    let r4 = world
        .seed(plain("Internet", Some(date(2026, 12, 20)?), monthly(20)?)?)
        .await?;
    let r5 = world
        .seed(insurance(
            "Life insurance",
            Some(date(2027, 3, 1)?),
            false,
            None,
        )?)
        .await?;
    world
        .seed(insurance(
            "Old insurance",
            Some(date(2027, 1, 1)?),
            true,
            Some(ctx.now),
        )?)
        .await?;
    let their_loan = LoanId::new_v4();
    let mut theirs = SeedItem::defaults(fx)?;
    theirs.family_id = fx.other_family_id;
    theirs.linked_loan_id = Some(their_loan);
    world.seed(theirs).await?;

    let s = |ids: &[RecurringPaymentId]| -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    };
    let cases = [
        (String::new(), s(&[r2, r4, r1, r3])),
        (
            "?include_inactive=true".to_owned(),
            s(&[r2, r4, r1, r5, r3]),
        ),
        (format!("?linked_loan_id={l1}"), s(&[r2])),
        (
            format!("?linked_loan_id={l1}&include_inactive=true"),
            s(&[r2, r5]),
        ),
        (format!("?linked_loan_id={l2}"), vec![]),
        (format!("?linked_loan_id={their_loan}"), vec![]),
    ];
    for (query, expected) in cases {
        let (status, list) = ctx.list(&query).await?;
        assert_eq!(status, StatusCode::OK, "{query}: {list}");
        assert_eq!(ids(&list), expected, "{query}");
    }
    let (_, list) = ctx.list("").await?;
    assert_eq!(list["items"][0]["kind"], "insurance");
    assert_eq!(list["items"][0]["linked_loan_id"], json!(l1));
    assert!(list.get("next_cursor").is_none(), "no pagination");

    assert_problem(
        ctx.app(),
        get_req(
            "/recurring?include_inactive=maybe",
            fx.member.user_id,
            &fx.fid(),
        )?,
        StatusCode::BAD_REQUEST,
        "INVALID_QUERY_PARAM",
    )
    .await?;
    Ok(())
}

// ─── Insurance link over HTTP (RC-17..20, slice B2) ───────────────────────────

fn insurance_post_body(
    account_id: domain::shared_kernel::AccountId,
    category_id: domain::shared_kernel::CategoryId,
    loan_id: LoanId,
) -> Value {
    json!({
        "name": "Home insurance",
        "kind": "insurance",
        "amount": { "amount": "1200.00", "currency": "EUR" },
        "is_variable_amount": false,
        "frequency": "annual",
        "frequency_config": { "due_day": 1, "anchor_month": 3 },
        "payment_account_id": account_id,
        "category_id": category_id,
        "linked_loan_id": loan_id
    })
}

#[tokio::test]
async fn rc_17_rc_18_rc_19_insurance_link_wire_codes_over_http() -> Result<()> {
    use domain::recurring::{LinkedLoanStatus, LinkedLoanView};
    use domain::shared_kernel::CurrencyCode;

    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let ae = account(fx.member.member_id, "EUR", false)?;
    ctx.world.add_account(fx.family_id, ae.clone()).await;

    let eur = CurrencyCode::try_new("EUR")?;
    let l1_active = LoanId::new_v4();
    let l2_other = LoanId::new_v4();
    let l3_deleted = LoanId::new_v4();
    let l4_paid_off = LoanId::new_v4();
    let l5_paused = LoanId::new_v4();
    let missing_loan = LoanId::new_v4();

    for view in [
        LinkedLoanView {
            loan_id: l1_active,
            family_id: fx.family_id,
            currency: eur.clone(),
            status: LinkedLoanStatus::Active,
            is_deleted: false,
        },
        LinkedLoanView {
            loan_id: l2_other,
            family_id: fx.other_family_id,
            currency: eur.clone(),
            status: LinkedLoanStatus::Active,
            is_deleted: false,
        },
        LinkedLoanView {
            loan_id: l3_deleted,
            family_id: fx.family_id,
            currency: eur.clone(),
            status: LinkedLoanStatus::Active,
            is_deleted: true,
        },
        LinkedLoanView {
            loan_id: l4_paid_off,
            family_id: fx.family_id,
            currency: eur.clone(),
            status: LinkedLoanStatus::PaidOff,
            is_deleted: false,
        },
        LinkedLoanView {
            loan_id: l5_paused,
            family_id: fx.family_id,
            currency: eur,
            status: LinkedLoanStatus::Paused,
            is_deleted: false,
        },
    ] {
        ctx.world.add_loan(view).await;
    }

    // RC-17 (a): Insurance + active EUR loan -> 201.
    let cat_id = fx.category.id();
    let ok_body = insurance_post_body(ae.account_id, cat_id, l1_active);
    let (status, created) = ctx.create(&ok_body).await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["linked_loan_id"], json!(l1_active));

    // RC-17 (b): non-insurance with linked_loan_id -> 422 INSURANCE_LINK_NOT_ALLOWED (before loan check).
    ctx.assert_create_problem(
        &with(
            insurance_post_body(ae.account_id, cat_id, missing_loan),
            "kind",
            json!("utility"),
        ),
        StatusCode::UNPROCESSABLE_ENTITY,
        "INSURANCE_LINK_NOT_ALLOWED",
    )
    .await?;

    // RC-18: other family -> 404, deleted -> 410, paid_off -> 409, missing -> 404, paused -> 201.
    for (loan_id, expected_status, expected_code) in [
        (l2_other, StatusCode::NOT_FOUND, "LOAN_NOT_FOUND"),
        (l3_deleted, StatusCode::GONE, "LOAN_DELETED"),
        (l4_paid_off, StatusCode::CONFLICT, "LOAN_NOT_ACTIVE"),
        (missing_loan, StatusCode::NOT_FOUND, "LOAN_NOT_FOUND"),
    ] {
        ctx.assert_create_problem(
            &insurance_post_body(ae.account_id, cat_id, loan_id),
            expected_status,
            expected_code,
        )
        .await?;
    }
    let (status, paused_resp) = ctx
        .create(&insurance_post_body(ae.account_id, cat_id, l5_paused))
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(paused_resp["linked_loan_id"], json!(l5_paused));

    // RC-19: MDL insurance linked to EUR loan -> 422 CURRENCY_MISMATCH.
    let mut mdl_body = insurance_post_body(fx.account.account_id, cat_id, l1_active);
    mdl_body["amount"] = json!({ "amount": "22000.00", "currency": "MDL" });
    ctx.assert_create_problem(
        &mdl_body,
        StatusCode::UNPROCESSABLE_ENTITY,
        "CURRENCY_MISMATCH",
    )
    .await?;
    Ok(())
}
