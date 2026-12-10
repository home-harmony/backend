//! Layer 2b tests for `GET /exchange-rates` (`specs/domain/exchange-rates.md` `FX-07`;
//! Sprint 5 B3).

mod common;

use std::sync::Arc;

use axum::{Router, http::StatusCode};
use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::json;

use common::{
    FakeExchangeRateReader, InMemoryCategoryRepo, InMemoryMembershipReader,
    InMemoryTransactionRepo, RoleMatrixFixture, assert_problem, get_req, send_json,
    test_app_with_rates,
};
use domain::{
    fx::{ExchangeRate, RateProvider},
    shared_kernel::CurrencyCode,
};
use infrastructure::events::SpyPublisher;

const EUR_ON_10TH: &str = "/exchange-rates?base_currency=MDL&quote_currency=EUR&date=2026-12-10";

#[tokio::test]
async fn fx_07_every_family_member_reads_the_looked_up_rate() {
    let fx = RoleMatrixFixture::new();
    let (app, _) = app_with_fx_04_rows(&fx).await;

    for actor in [
        &fx.owner,
        &fx.member,
        &fx.child,
        &fx.guest_none,
        &fx.guest_view,
        &fx.guest_record_own,
        &fx.guest_record_any,
    ] {
        let req = get_req(EUR_ON_10TH, Some(actor.user_id), Some(&fx.family_header()))
            .unwrap_or_else(|err| panic!("{err}"));
        let (status, _, body) = send_json(app.clone(), req)
            .await
            .unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(status, StatusCode::OK, "{:?}: {body}", actor.role);
        assert_eq!(
            body,
            json!({
                "base_currency": "MDL",
                "quote_currency": "EUR",
                "rate": "19.35000000",
                "rate_date": "2026-12-10",
                "provider": "bnm",
                "is_derived": false
            })
        );
    }
}

#[tokio::test]
async fn fx_07_defaults_to_today_reports_missing_pairs_and_validates_the_query() {
    let fx = RoleMatrixFixture::new();
    let (app, rates) = app_with_fx_04_rows(&fx).await;
    let owner = Some(fx.owner.user_id);
    let family = fx.family_header();

    // No `date`: the lookup runs for today (UTC); today >= 2026-12-10, so the newest bnm row.
    let req = get_req(
        "/exchange-rates?base_currency=MDL&quote_currency=EUR",
        owner,
        Some(&family),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let (status, _, body) = send_json(app.clone(), req)
        .await
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rate_date"], "2026-12-10");
    assert_eq!(
        rates.candidate_dates().await.last(),
        Some(&Utc::now().date_naive())
    );

    let gbp = get_req(
        "/exchange-rates?base_currency=MDL&quote_currency=GBP",
        owner,
        Some(&family),
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let problem = assert_problem(
        app.clone(),
        gbp,
        StatusCode::UNPROCESSABLE_ENTITY,
        "EXCHANGE_RATE_UNAVAILABLE",
    )
    .await
    .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(problem["missing_pairs"], json!(["GBP/MDL"]));

    let no_quote = get_req("/exchange-rates?base_currency=MDL", owner, Some(&family))
        .unwrap_or_else(|err| panic!("{err}"));
    assert_problem(
        app.clone(),
        no_quote,
        StatusCode::BAD_REQUEST,
        "INVALID_QUERY_PARAM",
    )
    .await
    .unwrap_or_else(|err| panic!("{err}"));

    // Family-route guards, as on every family route.
    let no_claims = get_req(EUR_ON_10TH, None, Some(&family)).unwrap_or_else(|err| panic!("{err}"));
    assert_problem(
        app.clone(),
        no_claims,
        StatusCode::UNAUTHORIZED,
        "MISSING_CLAIMS",
    )
    .await
    .unwrap_or_else(|err| panic!("{err}"));
    let no_family = get_req(EUR_ON_10TH, owner, None).unwrap_or_else(|err| panic!("{err}"));
    assert_problem(
        app.clone(),
        no_family,
        StatusCode::BAD_REQUEST,
        "MISSING_FAMILY_ID",
    )
    .await
    .unwrap_or_else(|err| panic!("{err}"));
    let outsider = get_req(EUR_ON_10TH, Some(fx.outsider_user_id), Some(&family))
        .unwrap_or_else(|err| panic!("{err}"));
    assert_problem(app, outsider, StatusCode::FORBIDDEN, "USER_NOT_IN_FAMILY")
        .await
        .unwrap_or_else(|err| panic!("{err}"));
}

async fn app_with_fx_04_rows(fx: &RoleMatrixFixture) -> (Router, Arc<FakeExchangeRateReader>) {
    let rates = Arc::new(FakeExchangeRateReader::default());
    rates
        .set_rows(vec![
            row(RateProvider::Bnm, "MDL", "EUR", dec!(19.30), 8),
            row(RateProvider::Bnm, "MDL", "EUR", dec!(19.35), 10),
            row(RateProvider::Ecb, "MDL", "EUR", dec!(19.40), 10),
            row(RateProvider::Bnm, "MDL", "USD", dec!(18.40), 10),
            row(RateProvider::Bnm, "MDL", "RON", dec!(4.05), 9),
            row(RateProvider::Ecb, "USD", "EUR", dec!(1.0512), 9),
        ])
        .await;
    let cat_repo = Arc::new(InMemoryCategoryRepo::default());
    let tx_repo = Arc::new(InMemoryTransactionRepo::new(
        vec![],
        cat_repo.shared_store(),
    ));
    let app = test_app_with_rates(
        cat_repo,
        tx_repo,
        Arc::new(InMemoryMembershipReader::from_fixture_with_currency(
            fx, "MDL",
        )),
        Arc::clone(&rates),
        Arc::new(SpyPublisher::new()),
    );
    (app, rates)
}

fn row(provider: RateProvider, base: &str, quote: &str, value: Decimal, day: u32) -> ExchangeRate {
    let code = |c: &str| CurrencyCode::try_new(c).unwrap_or_else(|_| unreachable!());
    let date = NaiveDate::from_ymd_opt(2026, 12, day).unwrap_or(NaiveDate::MIN);
    ExchangeRate::new(provider, code(base), code(quote), value, date)
        .unwrap_or_else(|err| panic!("fixture row: {err:?}"))
}
