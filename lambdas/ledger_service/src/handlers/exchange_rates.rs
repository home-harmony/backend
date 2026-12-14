//! `GET /exchange-rates` — the official rate for a currency pair on a date (`FX-07`,
//! ADR-0016 amendment 2026-12-10). Open to every family member (`ViewFamilyWorkspace`).

use axum::{
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;

use api::{
    auth::AuthClaims,
    errors::{ApiError, domain_error_response},
    response::ok,
};
use domain::{
    errors::DomainError,
    fx::{ExchangeRateRepository, FxError, RATE_SCALE, lookup_rate, pair_label},
};

use crate::{
    app_state::AppState,
    dto::{ExchangeRateQuery, ExchangeRateResponse},
};

/// `GET /exchange-rates?base_currency=&quote_currency=&date=` (`FX-07`).
pub async fn get_exchange_rate<C, T, M, E, P>(
    State(state): State<AppState<C, T, M, E, P>>,
    _claims: AuthClaims,
    query: Result<Query<ExchangeRateQuery>, QueryRejection>,
) -> Response
where
    C: Send + Sync + 'static,
    T: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: ExchangeRateRepository + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let params = match query {
        Ok(Query(q)) => q,
        Err(err) => {
            return ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_QUERY_PARAM",
                err.body_text(),
            )
            .into_response();
        }
    };
    match exchange_rate_workflow(&*state.rate_reader, params).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn exchange_rate_workflow<E: ExchangeRateRepository>(
    repo: &E,
    params: ExchangeRateQuery,
) -> Result<ExchangeRateResponse, DomainError> {
    let on_date = params.date.unwrap_or_else(|| Utc::now().date_naive());
    let (base, quote) = (params.base_currency, params.quote_currency);
    let rows = repo.find_candidates(&base, &quote, on_date).await?;
    let Some(found) = lookup_rate(&rows, &base, &quote, on_date) else {
        return Err(DomainError::Fx(FxError::ExchangeRateUnavailable {
            missing_pairs: vec![pair_label(&base, &quote)],
        }));
    };
    let mut rate = found.rate;
    rate.rescale(RATE_SCALE);
    Ok(ExchangeRateResponse {
        base_currency: base,
        quote_currency: quote,
        rate,
        rate_date: found.rate_date,
        provider: found.provider.as_str(),
        is_derived: found.is_derived,
    })
}
