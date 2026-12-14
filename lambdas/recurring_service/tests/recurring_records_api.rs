//! Layer 2b Axum `oneshot()` tests of recurring payment records
//! (`POST/GET /recurring/{id}/records`, `POST /recurring/{id}/records/{record_id}/reverse`).

mod common;

use std::sync::Arc;

use anyhow::{Result, anyhow};
use axum::{
    Router,
    http::{Method, StatusCode},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use common::{
    Fixture, InMemoryWorld, SeedItem, account, assert_problem, assert_security_headers, date,
    delete_req, get_req, irregular, money, put_req, raw_request, record_body, record_req,
    reverse_req, send, send_json, spec_now, utc,
};
use domain::{
    events::DomainEvent,
    recurring::RecurringEvent,
    shared_kernel::{RecurringPaymentId, UserId},
};
use infrastructure::{db::pagination::PageCursor, events::SpyPublisher};

struct Ctx {
    fx: Fixture,
    world: Arc<InMemoryWorld>,
    spy: Arc<SpyPublisher>,
    now: DateTime<Utc>,
}

impl Ctx {
    fn new() -> Result<Self> {
        Self::at(spec_now()?)
    }

    fn at(now: DateTime<Utc>) -> Result<Self> {
        let fx = Fixture::new()?;
        let world = Arc::new(fx.world());
        Ok(Self {
            fx,
            world,
            spy: Arc::new(SpyPublisher::new()),
            now,
        })
    }

    fn app(&self) -> Router {
        self.fx.app(&self.world, &self.spy, self.now)
    }

    async fn seed(&self, item: SeedItem) -> Result<RecurringPaymentId> {
        self.world.seed(item).await
    }

    async fn seed_default(&self) -> Result<RecurringPaymentId> {
        self.seed(SeedItem::defaults(&self.fx)?).await
    }

    /// `POST /recurring/{id}/records` as `user` with key `key`.
    async fn record_as(
        &self,
        user: UserId,
        id: RecurringPaymentId,
        key: Uuid,
        body: &Value,
    ) -> Result<(StatusCode, Value)> {
        send_json(self.app(), record_req(id, user, &self.fx.fid(), key, body)?).await
    }

    /// `POST /recurring/{id}/records` as `M1` with a fresh key.
    async fn record(
        &self,
        id: RecurringPaymentId,
        amount: &str,
        paid: &str,
    ) -> Result<(StatusCode, Value)> {
        let body = record_body(amount, paid);
        self.record_as(self.fx.member.user_id, id, Uuid::new_v4(), &body)
            .await
    }

    /// Records as `M1` and returns the new record's id.
    async fn record_ok(&self, id: RecurringPaymentId, amount: &str) -> Result<String> {
        let (status, record) = self.record(id, amount, "2026-12-14").await?;
        anyhow::ensure!(status == StatusCode::CREATED, "{status}: {record}");
        Ok(str_of(&record, "id"))
    }

    async fn record_problem(
        &self,
        id: RecurringPaymentId,
        body: &Value,
        status: StatusCode,
        code: &str,
    ) -> Result<()> {
        let req = record_req(
            id,
            self.fx.member.user_id,
            &self.fx.fid(),
            Uuid::new_v4(),
            body,
        )?;
        assert_problem(self.app(), req, status, code).await?;
        Ok(())
    }

    async fn reverse(
        &self,
        id: RecurringPaymentId,
        record_id: &str,
    ) -> Result<(StatusCode, Value)> {
        let req = reverse_req(id, record_id, self.fx.member.user_id, &self.fx.fid())?;
        send_json(self.app(), req).await
    }

    async fn reverse_problem(
        &self,
        id: RecurringPaymentId,
        record_id: &str,
        status: StatusCode,
        code: &str,
    ) -> Result<()> {
        let req = reverse_req(id, record_id, self.fx.member.user_id, &self.fx.fid())?;
        assert_problem(self.app(), req, status, code).await?;
        Ok(())
    }

    async fn item_json(&self, id: RecurringPaymentId) -> Result<Value> {
        let uri = format!("/recurring/{id}");
        let (status, body) = send_json(
            self.app(),
            get_req(&uri, self.fx.member.user_id, &self.fx.fid())?,
        )
        .await?;
        anyhow::ensure!(status == StatusCode::OK, "{status}: {body}");
        Ok(body)
    }

    async fn next_due(&self, id: RecurringPaymentId) -> Result<Value> {
        Ok(self.item_json(id).await?["next_due_date"].clone())
    }

    async fn records_page(
        &self,
        id: RecurringPaymentId,
        query: &str,
    ) -> Result<(StatusCode, Value)> {
        let uri = format!("/recurring/{id}/records{query}");
        send_json(
            self.app(),
            get_req(&uri, self.fx.member.user_id, &self.fx.fid())?,
        )
        .await
    }

    async fn recurring_events(&self) -> Result<Vec<RecurringEvent>> {
        self.spy
            .events()
            .await
            .into_iter()
            .map(|event| match event {
                DomainEvent::Recurring(event) => Ok(event),
                other => Err(anyhow!("unexpected event {other:?}")),
            })
            .collect()
    }

    /// Deactivates the default item through `PUT` (schedule unchanged).
    async fn deactivate(&self, id: RecurringPaymentId) -> Result<()> {
        let fx = &self.fx;
        let body = json!({
            "name": "Electricity",
            "kind": "utility",
            "amount": { "amount": "450.00", "currency": "MDL" },
            "is_variable_amount": true,
            "frequency": "monthly",
            "frequency_config": { "due_day": 15 },
            "payment_account_id": fx.account.account_id,
            "category_id": fx.category.id(),
            "is_active": false,
        });
        let uri = format!("/recurring/{id}");
        let (status, resp) = send_json(
            self.app(),
            put_req(&uri, fx.member.user_id, &fx.fid(), &body)?,
        )
        .await?;
        anyhow::ensure!(status == StatusCode::OK, "{status}: {resp}");
        Ok(())
    }
}

fn str_of(value: &Value, field: &str) -> String {
    value[field].as_str().unwrap_or_default().to_owned()
}

// ─── Record ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn rc_22_post_record_returns_201_pending_advances_due_date_and_emits_event() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let id = ctx.seed_default().await?;
    let key = Uuid::new_v4();
    let body = record_body("463.20", "2026-12-14");
    let resp = send(
        ctx.app(),
        record_req(id, fx.member.user_id, &fx.fid(), key, &body)?,
    )
    .await?;
    assert_eq!(resp.status, StatusCode::CREATED);
    assert_security_headers(&resp.headers)?;
    let record: Value = serde_json::from_slice(&resp.body)?;
    let record_id = str_of(&record, "id");
    assert_eq!(Uuid::parse_str(&record_id)?.get_version_num(), 7);
    assert_eq!(
        record,
        json!({
            "id": record_id,
            "recurring_payment_id": id,
            "actual_amount": { "amount": "463.20", "currency": "MDL" },
            "paid_date": "2026-12-14",
            "payment_account_id": fx.account.account_id,
            "category_id": fx.category.id(),
            "recorded_by": fx.member.member_id,
            "prev_next_due_date": "2026-12-15",
            "ledger_status": "pending",
            "linked_transaction_id": null,
            "reversed_at": null,
            "reversed_by": null,
            "reversal_transaction_id": null,
            "idempotency_key": key,
            "created_at": "2026-12-14T10:00:00Z",
        })
    );
    assert_eq!(ctx.next_due(id).await?, "2027-01-15");

    let events = ctx.recurring_events().await?;
    let [
        RecurringEvent::RecurringPaymentRecorded {
            family_id,
            recurring_payment_id,
            recurring_payment_name,
            record_id: event_record_id,
            payment_account_id,
            category_id,
            actual_amount,
            paid_date,
            recorded_by,
            occurred_at,
        },
    ] = events.as_slice()
    else {
        panic!("expected exactly [RecurringPaymentRecorded], got {events:?}");
    };
    assert_eq!(*family_id, fx.family_id);
    assert_eq!(*recurring_payment_id, id);
    assert_eq!(recurring_payment_name.as_ref(), "Electricity");
    assert_eq!(event_record_id.to_string(), record_id);
    assert_eq!(*payment_account_id, fx.account.account_id);
    assert_eq!(*category_id, fx.category.id());
    assert_eq!(*actual_amount, money("463.20", "MDL")?);
    assert_eq!(*paid_date, date(2026, 12, 14)?);
    assert_eq!(*recorded_by, fx.member.member_id);
    assert_eq!(*occurred_at, ctx.now);

    // Each record covers exactly one period.
    let (status, second) = ctx.record(id, "450.00", "2026-12-14").await?;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["prev_next_due_date"], "2027-01-15");
    assert_eq!(ctx.next_due(id).await?, "2027-02-15");
    Ok(())
}

#[tokio::test]
async fn rc_23_actual_amount_must_be_positive_and_in_the_item_currency() -> Result<()> {
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;
    for amount in ["0.00", "-5.00"] {
        let body = record_body(amount, "2026-12-14");
        ctx.record_problem(id, &body, unprocessable, "NON_POSITIVE_AMOUNT")
            .await?;
    }
    let eur = json!({
        "actual_amount": { "amount": "463.20", "currency": "EUR" },
        "paid_date": "2026-12-14",
    });
    ctx.record_problem(id, &eur, unprocessable, "CURRENCY_MISMATCH")
        .await?;
    assert!(ctx.world.records_of(id).await.is_empty());
    assert_eq!(ctx.next_due(id).await?, "2026-12-15");
    assert!(ctx.spy.events().await.is_empty());

    for amount in ["0.01", "900.00"] {
        let (status, body) = ctx.record(id, amount, "2026-12-14").await?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    Ok(())
}

#[tokio::test]
async fn rc_24_paid_date_window_is_creation_date_to_tomorrow_over_http() -> Result<()> {
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;
    for paid in ["2026-11-19", "2026-12-16"] {
        let body = record_body("463.20", paid);
        ctx.record_problem(id, &body, unprocessable, "INVALID_PAYMENT_DATE")
            .await?;
    }
    assert_eq!(ctx.next_due(id).await?, "2026-12-15");
    for paid in ["2026-11-20", "2026-12-15", "2026-12-01"] {
        let (status, body) = ctx.record(id, "463.20", paid).await?;
        assert_eq!(status, StatusCode::CREATED, "{paid}: {body}");
    }
    // The date is checked before the amount.
    let body = record_body("-1.00", "2026-12-16");
    ctx.record_problem(id, &body, unprocessable, "INVALID_PAYMENT_DATE")
        .await
}

#[tokio::test]
async fn rc_25_item_state_maps_to_404_and_409() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let body = record_body("463.20", "2026-12-14");
    let (not_found, nf_code) = (StatusCode::NOT_FOUND, "RECURRING_PAYMENT_NOT_FOUND");

    // (a) inactive, also before the date and the amount.
    let mut inactive = SeedItem::defaults(fx)?;
    inactive.is_active = false;
    let inactive = ctx.seed(inactive).await?;
    let before_date_and_amount = [
        body.clone(),
        record_body("463.20", "2026-12-16"),
        record_body("-1.00", "2026-12-16"),
        record_body("0.00", "2026-12-14"),
    ];
    for body in before_date_and_amount {
        ctx.record_problem(
            inactive,
            &body,
            StatusCode::CONFLICT,
            "RECURRING_PAYMENT_INACTIVE",
        )
        .await?;
    }

    // (b) soft-deleted, active and inactive.
    for is_active in [true, false] {
        let mut deleted = SeedItem::defaults(fx)?;
        deleted.is_active = is_active;
        deleted.deleted_at = Some(ctx.now);
        let deleted = ctx.seed(deleted).await?;
        for body in [body.clone(), record_body("0.00", "2026-12-14")] {
            ctx.record_problem(deleted, &body, not_found, nf_code)
                .await?;
        }
    }

    // An id of no item and another family's item.
    let mut theirs = SeedItem::defaults(fx)?;
    theirs.family_id = fx.other_family_id;
    let theirs = ctx.seed(theirs).await?;
    for id in [RecurringPaymentId::new_v4(), theirs] {
        for body in [body.clone(), record_body("0.00", "2026-12-14")] {
            ctx.record_problem(id, &body, not_found, nf_code).await?;
        }
    }
    assert!(ctx.spy.events().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn rc_25_deleted_account_or_category_is_410_and_deleted_item_wins() -> Result<()> {
    let body = record_body("463.20", "2026-12-14");

    // (c) account soft-deleted since creation; (e) a deleted item is checked first.
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    ctx.world.delete_account(ctx.fx.account.account_id).await;
    for body in [body.clone(), record_body("0.00", "2026-12-14")] {
        ctx.record_problem(id, &body, StatusCode::GONE, "ACCOUNT_DELETED")
            .await?;
    }
    let mut deleted = SeedItem::defaults(&ctx.fx)?;
    deleted.deleted_at = Some(ctx.now);
    let deleted = ctx.seed(deleted).await?;
    ctx.record_problem(
        deleted,
        &body,
        StatusCode::NOT_FOUND,
        "RECURRING_PAYMENT_NOT_FOUND",
    )
    .await?;

    // (d) category soft-deleted since creation.
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    ctx.world.delete_category(ctx.fx.category.id()).await;
    ctx.record_problem(id, &body, StatusCode::GONE, "CATEGORY_DELETED")
        .await?;
    assert!(ctx.world.records_of(id).await.is_empty());
    assert!(ctx.spy.events().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn rc_26_irregular_item_records_without_a_due_date() -> Result<()> {
    let ctx = Ctx::new()?;
    let mut item = SeedItem::defaults(&ctx.fx)?;
    item.schedule = irregular()?;
    item.next_due_date = None;
    let id = ctx.seed(item).await?;
    let (status, record) = ctx.record(id, "1250.00", "2026-12-14").await?;
    assert_eq!(status, StatusCode::CREATED, "{record}");
    assert_eq!(record["prev_next_due_date"], Value::Null);
    assert_eq!(ctx.next_due(id).await?, Value::Null);
    assert!(matches!(
        ctx.recurring_events().await?.as_slice(),
        [RecurringEvent::RecurringPaymentRecorded { .. }]
    ));
    Ok(())
}

#[tokio::test]
async fn rc_27_replay_returns_200_original_and_any_difference_is_409() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let id = ctx.seed_default().await?;
    let other_item = ctx.seed_default().await?;
    let key = Uuid::new_v4();
    let body = record_body("463.20", "2026-12-14");
    let (status, original) = ctx.record_as(fx.member.user_id, id, key, &body).await?;
    assert_eq!(status, StatusCode::CREATED, "{original}");

    // (a) identical replay.
    let (status, replay) = ctx.record_as(fx.member.user_id, id, key, &body).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay, original);
    assert_eq!(ctx.spy.events().await.len(), 1, "no event on replay");

    // (b)–(e) conflicts, never 403.
    let conflicts = [
        (fx.member.user_id, id, record_body("463.21", "2026-12-14")),
        (fx.member.user_id, id, record_body("463.20", "2026-12-13")),
        (fx.owner.user_id, id, body.clone()),
        (fx.member.user_id, other_item, body.clone()),
    ];
    for (user, item, conflict) in conflicts {
        let req = record_req(item, user, &fx.fid(), key, &conflict)?;
        assert_problem(ctx.app(), req, StatusCode::CONFLICT, "IDEMPOTENCY_CONFLICT").await?;
    }
    // Only a positive amount is replay-checked: a reused key with a non-positive one is 422.
    let req = record_req(
        id,
        fx.member.user_id,
        &fx.fid(),
        key,
        &record_body("-463.20", "2026-12-14"),
    )?;
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;
    assert_problem(ctx.app(), req, unprocessable, "NON_POSITIVE_AMOUNT").await?;
    assert_eq!(ctx.world.records_of(id).await.len(), 1);
    assert!(ctx.world.records_of(other_item).await.is_empty());
    assert_eq!(ctx.next_due(id).await?, "2027-01-15");
    assert_eq!(ctx.spy.events().await.len(), 1);

    // The same key in another family is independent.
    let their_account = account(fx.other_owner.member_id, "MDL", false)?;
    let mut theirs = SeedItem::defaults(fx)?;
    theirs.family_id = fx.other_family_id;
    theirs.payment_account_id = their_account.account_id;
    ctx.world
        .add_account(fx.other_family_id, their_account)
        .await;
    let theirs = ctx.seed(theirs).await?;
    let req = record_req(theirs, fx.other_owner.user_id, &fx.other_fid(), key, &body)?;
    let (status, created) = send_json(ctx.app(), req).await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    Ok(())
}

#[tokio::test]
async fn rc_27_missing_or_malformed_idempotency_key_is_400() -> Result<()> {
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    let missing = record_body("463.20", "2026-12-14");
    let mut malformed = missing.clone();
    malformed["idempotency_key"] = json!("not-a-uuid");
    let mut null_key = missing.clone();
    null_key["idempotency_key"] = Value::Null;
    for body in [missing, malformed, null_key] {
        let body = body.to_string();
        let req = raw_request(
            Method::POST,
            &format!("/recurring/{id}/records"),
            ctx.fx.member.user_id,
            &ctx.fx.fid(),
            Some(&body),
        )?;
        assert_problem(ctx.app(), req, StatusCode::BAD_REQUEST, "INVALID_JSON").await?;
    }
    assert!(ctx.world.records_of(id).await.is_empty());
    Ok(())
}

// ─── Reverse ───────────────────────────────────────────────────────────────────

fn reversal_now() -> Result<DateTime<Utc>> {
    utc(2026, 12, 14, 12, 0)
}

/// Item `R` with records `P1`, `P2`; `next_due_date = 2027-02-15`.
async fn two_records(ctx: &Ctx) -> Result<(RecurringPaymentId, String, String)> {
    let id = ctx.seed_default().await?;
    let p1 = ctx.record_ok(id, "450.00").await?;
    let p2 = ctx.record_ok(id, "450.00").await?;
    anyhow::ensure!(ctx.next_due(id).await? == "2027-02-15");
    Ok((id, p1, p2))
}

#[tokio::test]
async fn rc_28_reverse_latest_restores_due_date_and_emits_event() -> Result<()> {
    let ctx = Ctx::at(reversal_now()?)?;
    let fx = &ctx.fx;
    let (id, p1, p2) = two_records(&ctx).await?;
    let before = ctx.spy.events().await.len();

    let (status, reversed) = ctx.reverse(id, &p2).await?;
    assert_eq!(status, StatusCode::OK, "{reversed}");
    assert_eq!(reversed["id"], p2.as_str());
    assert_eq!(reversed["prev_next_due_date"], "2027-01-15");
    assert_eq!(reversed["reversed_at"], "2026-12-14T12:00:00Z");
    assert_eq!(reversed["reversed_by"], json!(fx.member.member_id));
    assert_eq!(ctx.next_due(id).await?, "2027-01-15");
    let events = ctx.recurring_events().await?;
    assert_eq!(
        events[before..],
        [RecurringEvent::RecurringPaymentRecordReversed {
            family_id: fx.family_id,
            recurring_payment_id: id,
            record_id: p2.parse()?,
            reversed_by: fx.member.member_id,
            occurred_at: ctx.now,
        }]
    );

    let (status, reversed) = ctx.reverse(id, &p1).await?;
    assert_eq!(status, StatusCode::OK, "{reversed}");
    assert_eq!(ctx.next_due(id).await?, "2026-12-15");
    Ok(())
}

#[tokio::test]
async fn rc_29_only_the_latest_non_reversed_record_is_reversible() -> Result<()> {
    let ctx = Ctx::at(reversal_now()?)?;
    let (id, p1, p2) = two_records(&ctx).await?;
    let (conflict, code) = (StatusCode::CONFLICT, "RECURRING_RECORD_NOT_REVERSIBLE");
    ctx.reverse_problem(id, &p1, conflict, code).await?;
    assert_eq!(ctx.next_due(id).await?, "2027-02-15");

    let (status, _) = ctx.reverse(id, &p2).await?;
    assert_eq!(status, StatusCode::OK);
    let events_after_reverse = ctx.spy.events().await.len();
    ctx.reverse_problem(id, &p2, conflict, code).await?;
    assert_eq!(ctx.spy.events().await.len(), events_after_reverse);

    // A record of another item is not found.
    let other = ctx.seed_default().await?;
    ctx.reverse_problem(
        other,
        &p1,
        StatusCode::NOT_FOUND,
        "RECURRING_PAYMENT_NOT_FOUND",
    )
    .await
}

#[tokio::test]
async fn rc_29_malformed_record_id_is_400() -> Result<()> {
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    for raw in ["garbage".to_owned(), Uuid::new_v4().to_string()] {
        ctx.reverse_problem(
            id,
            &raw,
            StatusCode::BAD_REQUEST,
            "INVALID_RECURRING_RECORD_ID",
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn rc_30_inactive_item_reverses_and_deleted_item_is_404() -> Result<()> {
    // (a) inactive: allowed, the item stays inactive.
    let ctx = Ctx::at(reversal_now()?)?;
    let (id, _, p2) = two_records(&ctx).await?;
    ctx.deactivate(id).await?;
    let (status, body) = ctx.reverse(id, &p2).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item = ctx.item_json(id).await?;
    assert_eq!(item["is_active"], false);
    assert_eq!(item["next_due_date"], "2027-01-15");

    // (b) soft-deleted: not found.
    let ctx = Ctx::at(reversal_now()?)?;
    let (id, _, p2) = two_records(&ctx).await?;
    let uri = format!("/recurring/{id}");
    let resp = send(
        ctx.app(),
        delete_req(&uri, ctx.fx.member.user_id, &ctx.fx.fid())?,
    )
    .await?;
    assert_eq!(resp.status, StatusCode::NO_CONTENT);
    ctx.reverse_problem(
        id,
        &p2,
        StatusCode::NOT_FOUND,
        "RECURRING_PAYMENT_NOT_FOUND",
    )
    .await
}

#[tokio::test]
async fn rc_30_irregular_item_reversal_keeps_due_date_null() -> Result<()> {
    let ctx = Ctx::at(reversal_now()?)?;
    let mut item = SeedItem::defaults(&ctx.fx)?;
    item.schedule = irregular()?;
    item.next_due_date = None;
    let id = ctx.seed(item).await?;
    let p3 = ctx.record_ok(id, "1250.00").await?;
    let (status, body) = ctx.reverse(id, &p3).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ctx.next_due(id).await?, Value::Null);
    assert!(matches!(
        ctx.recurring_events().await?.last(),
        Some(RecurringEvent::RecurringPaymentRecordReversed { .. })
    ));
    Ok(())
}

// ─── List records ──────────────────────────────────────────────────────────────

fn page_ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .map(|items| items.iter().map(|r| str_of(r, "id")).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn rc_31_records_page_newest_first_with_keyset_cursor() -> Result<()> {
    let ctx = Ctx::new()?;
    let id = ctx.seed_default().await?;
    let mut p = Vec::new();
    for _ in 0..4 {
        p.push(ctx.record_ok(id, "450.00").await?);
    }
    let (status, _) = ctx.reverse(id, &p[3]).await?;
    assert_eq!(status, StatusCode::OK);
    p.push(ctx.record_ok(id, "450.00").await?);

    let (status, first) = ctx.records_page(id, "?limit=2").await?;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(page_ids(&first), [p[4].clone(), p[3].clone()]);
    assert_eq!(first["has_more"], true);
    assert!(
        first["items"][1]["reversed_at"].is_string(),
        "P4 is reversed"
    );
    let cursor = str_of(&first, "next_cursor");

    let (_, second) = ctx
        .records_page(id, &format!("?limit=2&cursor={cursor}"))
        .await?;
    assert_eq!(page_ids(&second), [p[2].clone(), p[1].clone()]);
    assert_eq!(second["has_more"], true);
    let cursor = str_of(&second, "next_cursor");

    let (_, third) = ctx
        .records_page(id, &format!("?limit=2&cursor={cursor}"))
        .await?;
    assert_eq!(page_ids(&third), [p[0].clone()]);
    assert_eq!(third["has_more"], false);
    assert_eq!(third["next_cursor"], Value::Null);

    let (_, all) = ctx.records_page(id, "").await?;
    assert_eq!(page_ids(&all).len(), 5, "limit defaults to 50");
    assert_eq!(all["has_more"], false);
    Ok(())
}

#[tokio::test]
async fn rc_31_invalid_limit_cursor_and_deleted_item() -> Result<()> {
    let ctx = Ctx::new()?;
    let fx = &ctx.fx;
    let id = ctx.seed_default().await?;
    let list = |query: &str| {
        get_req(
            &format!("/recurring/{id}/records{query}"),
            fx.member.user_id,
            &fx.fid(),
        )
    };
    for query in ["?limit=0", "?limit=51"] {
        assert_problem(
            ctx.app(),
            list(query)?,
            StatusCode::BAD_REQUEST,
            "INVALID_PAGE_LIMIT",
        )
        .await?;
    }
    let v4_cursor = PageCursor::new(ctx.now, Uuid::new_v4()).encode();
    for cursor in ["garbage".to_owned(), v4_cursor] {
        let req = list(&format!("?cursor={cursor}"))?;
        assert_problem(ctx.app(), req, StatusCode::BAD_REQUEST, "INVALID_CURSOR").await?;
    }

    let mut deleted = SeedItem::defaults(fx)?;
    deleted.deleted_at = Some(ctx.now);
    let deleted = ctx.seed(deleted).await?;
    let req = get_req(
        &format!("/recurring/{deleted}/records"),
        fx.member.user_id,
        &fx.fid(),
    )?;
    assert_problem(
        ctx.app(),
        req,
        StatusCode::NOT_FOUND,
        "RECURRING_PAYMENT_NOT_FOUND",
    )
    .await?;
    Ok(())
}
