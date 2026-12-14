//! Recurring payment record handlers (`POST/GET /recurring/{id}/records`,
//! `POST /recurring/{id}/records/{record_id}/reverse`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, ok},
};
use domain::{
    errors::DomainError,
    ledger::{AccountAccessReader, CategoryRepository},
    recurring::{
        RecordIdempotencyPayload, RecordListFilter, RecordPaymentInput, RecordPaymentOutcome,
        RecurringError, RecurringPaymentRecord, RecurringPaymentRepository,
    },
    shared_kernel::{EventPublisher, PositiveMoney, RecurringPaymentId, RecurringPaymentRecordId},
};
use infrastructure::db::pagination::{MAX_PAGE_SIZE, Page, PageCursor, PageLimit};

use super::{
    items::load_live_item, parse_path_record_id, parse_path_recurring_payment_id,
    parse_signed_money, publish_best_effort,
};
use crate::{
    app_state::AppState,
    dto::{ListRecordsQuery, RecordRecurringPaymentRequest, RecurringPaymentRecordResponse},
};

/// `POST /recurring/{id}/records` — records one payment (`ManageRecurring` + ledger rights on
/// the item's account; `RC-22..27`). `201` when created, `200` with the stored record on an
/// exact replay of the body's `idempotency_key`.
pub async fn post_record<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<RecordRecurringPaymentRequest>,
) -> Response
where
    R: RecurringPaymentRepository + 'static,
    A: AccountAccessReader + 'static,
    C: CategoryRepository + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + 'static,
{
    let id = match parse_path_recurring_payment_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match record_workflow(&state, &claims, id, req).await {
        Ok((StatusCode::CREATED, resp)) => created(resp).into_response(),
        Ok((_, resp)) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /recurring/{id}/records` — records of one item, newest first, keyset pagination
/// (`ViewRecurring`; `RC-31`).
pub async fn get_records<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    query: Result<Query<ListRecordsQuery>, QueryRejection>,
) -> Response
where
    R: RecurringPaymentRepository + 'static,
    A: Send + Sync + 'static,
    C: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let id = match parse_path_recurring_payment_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_records_query(query) {
        Ok(parsed) => parsed,
        Err(err) => return err.into_response(),
    };
    match list_records_workflow(&*state.recurring_repo, &claims, id, parsed).await {
        Ok(page) => ok(page).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /recurring/{id}/records/{record_id}/reverse` — reverses the latest non-reversed record
/// and restores `next_due_date` (`ManageRecurring` + ledger rights on the record's account;
/// `RC-28..30`).
pub async fn post_reverse_record<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    Path((raw_id, raw_record_id)): Path<(String, String)>,
) -> Response
where
    R: RecurringPaymentRepository + 'static,
    A: Send + Sync + 'static,
    C: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + 'static,
{
    let id = match parse_path_recurring_payment_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let record_id = match parse_path_record_id(&raw_record_id) {
        Ok(record_id) => record_id,
        Err(resp) => return *resp,
    };
    match reverse_workflow(&state, &claims, id, record_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn record_workflow<R, A, C, L, M, P>(
    state: &AppState<R, A, C, L, M, P>,
    claims: &AuthClaims,
    id: RecurringPaymentId,
    req: RecordRecurringPaymentRequest,
) -> Result<(StatusCode, RecurringPaymentRecordResponse), DomainError>
where
    R: RecurringPaymentRepository,
    A: AccountAccessReader,
    C: CategoryRepository,
    P: EventPublisher,
{
    let signed = parse_signed_money(&req.actual_amount, "actual_amount")?;
    let input = RecordPaymentInput {
        actual_amount: signed.clone(),
        paid_date: req.paid_date,
        idempotency_key: req.idempotency_key,
    };
    if !signed.is_positive() {
        return Err(reject_non_positive(state, claims, id, input).await);
    }
    let idempotency_key = req.idempotency_key;
    let expected = RecordIdempotencyPayload {
        recurring_payment_id: id,
        recorded_by: claims.member_id,
        actual_amount: PositiveMoney::try_from(signed)?,
        paid_date: req.paid_date,
    };
    let actor = claims.actor();
    // `IMP-14`: one clock reading per request, reused across OCC retries.
    let now = state.now();
    let (outcome, events) = state
        .recurring_repo
        .record_payment(
            claims.family_id,
            id,
            idempotency_key,
            &expected,
            move |item, account, category| {
                item.record_payment_at(actor, account, category, input.clone(), now)
            },
        )
        .await?;
    match outcome {
        RecordPaymentOutcome::Created(record) => {
            publish_best_effort(&*state.publisher, &events).await;
            Ok((
                StatusCode::CREATED,
                RecurringPaymentRecordResponse::from(&record),
            ))
        }
        RecordPaymentOutcome::Replayed(record) => Ok((
            StatusCode::OK,
            RecurringPaymentRecordResponse::from(&record),
        )),
    }
}

/// A non-positive amount never reaches the idempotency check: the aggregate runs on a copy of
/// the item, purely for validation, so the error comes in the `RC-25` order (item, active,
/// account, category, `paid_date`, amount) and nothing is persisted or published.
async fn reject_non_positive<R, A, C, L, M, P>(
    state: &AppState<R, A, C, L, M, P>,
    claims: &AuthClaims,
    id: RecurringPaymentId,
    input: RecordPaymentInput,
) -> DomainError
where
    R: RecurringPaymentRepository,
    A: AccountAccessReader,
    C: CategoryRepository,
{
    match validate_non_positive(state, claims, id, input).await {
        Ok(()) => DomainError::Internal {
            message: "a non-positive recurring payment amount passed validation".to_owned(),
        },
        Err(err) => err,
    }
}

async fn validate_non_positive<R, A, C, L, M, P>(
    state: &AppState<R, A, C, L, M, P>,
    claims: &AuthClaims,
    id: RecurringPaymentId,
    input: RecordPaymentInput,
) -> Result<(), DomainError>
where
    R: RecurringPaymentRepository,
    A: AccountAccessReader,
    C: CategoryRepository,
{
    let family_id = claims.family_id;
    let mut item = state
        .recurring_repo
        .find_by_id(family_id, id)
        .await?
        .ok_or(RecurringError::RecurringPaymentNotFound {
            recurring_payment_id: id,
        })?;
    let account_id = item.payment_account_id();
    let account = state
        .account_reader
        .find_account_access(family_id, account_id)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    let category_id = item.category_id();
    let category = state
        .category_repo
        .find_visible_by_id(family_id, category_id)
        .await?
        .ok_or(DomainError::CategoryNotFound { category_id })?;
    item.record_payment_at(claims.actor(), &account, &category, input, state.now())?;
    Ok(())
}

async fn reverse_workflow<R, A, C, L, M, P>(
    state: &AppState<R, A, C, L, M, P>,
    claims: &AuthClaims,
    id: RecurringPaymentId,
    record_id: RecurringPaymentRecordId,
) -> Result<RecurringPaymentRecordResponse, DomainError>
where
    R: RecurringPaymentRepository,
    P: EventPublisher,
{
    let actor = claims.actor();
    // `IMP-14`: one clock reading per request, reused across OCC retries.
    let now = state.now();
    let (record, events) = state
        .recurring_repo
        .reverse_record(
            claims.family_id,
            id,
            record_id,
            move |item, record, latest_id, account| {
                item.reverse_latest_record_at(actor, latest_id, record, account, now)
            },
        )
        .await?;
    publish_best_effort(&*state.publisher, &events).await;
    Ok(RecurringPaymentRecordResponse::from(&record))
}

struct ParsedRecordsQuery {
    filter: RecordListFilter,
    limit: PageLimit,
}

async fn list_records_workflow<R: RecurringPaymentRepository>(
    repo: &R,
    claims: &AuthClaims,
    id: RecurringPaymentId,
    parsed: ParsedRecordsQuery,
) -> Result<Page<RecurringPaymentRecordResponse>, DomainError> {
    load_live_item(repo, claims.family_id, id).await?;
    let rows = repo
        .list_records_keyset(claims.family_id, id, parsed.filter)
        .await?;
    Ok(build_record_page(rows, parsed.limit))
}

fn build_record_page(
    rows: Vec<RecurringPaymentRecord>,
    limit: PageLimit,
) -> Page<RecurringPaymentRecordResponse> {
    let page = Page::from_limited_query_result(rows, limit, |record| {
        (record.created_at(), record.id().into_inner())
    });
    Page {
        items: page
            .items
            .iter()
            .map(RecurringPaymentRecordResponse::from)
            .collect(),
        next_cursor: page.next_cursor,
        has_more: page.has_more,
    }
}

fn parse_records_query(
    query: Result<Query<ListRecordsQuery>, QueryRejection>,
) -> Result<ParsedRecordsQuery, ApiError> {
    let Query(raw) = query.map_err(|err| {
        ApiError::problem(
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY_PARAM",
            err.body_text(),
        )
    })?;
    let cursor = raw.cursor.as_deref().map(parse_record_cursor).transpose()?;
    let limit = parse_record_limit(raw.limit.as_deref())?;
    let fetch_limit = u32::try_from(limit.query_limit_plus_one()).unwrap_or(MAX_PAGE_SIZE + 1);
    Ok(ParsedRecordsQuery {
        filter: RecordListFilter {
            cursor,
            fetch_limit,
        },
        limit,
    })
}

/// The cursor carries the last record's `(created_at, id)`; the keyset is the UUID v7 id alone.
fn parse_record_cursor(raw: &str) -> Result<RecurringPaymentRecordId, ApiError> {
    let cursor = PageCursor::decode(raw).map_err(|_| invalid_cursor())?;
    RecurringPaymentRecordId::try_from_uuid(cursor.id).map_err(|_| invalid_cursor())
}

/// `limit` defaults to `50` and must be `1..=50` (`RC-31`).
fn parse_record_limit(raw: Option<&str>) -> Result<PageLimit, ApiError> {
    let value = match raw {
        Some(value) => value.parse::<u32>().map_err(|_| invalid_page_limit())?,
        None => MAX_PAGE_SIZE,
    };
    PageLimit::try_new(value).map_err(|_| invalid_page_limit())
}

fn invalid_cursor() -> ApiError {
    ApiError::problem(
        StatusCode::BAD_REQUEST,
        "INVALID_CURSOR",
        "Invalid pagination cursor",
    )
}

fn invalid_page_limit() -> ApiError {
    ApiError::problem(
        StatusCode::BAD_REQUEST,
        "INVALID_PAGE_LIMIT",
        "Invalid limit; expected integer between 1 and 50",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_limit_defaults_to_fifty_and_rejects_out_of_range() {
        assert_eq!(parse_record_limit(None).unwrap().into_usize(), 50);
        assert_eq!(parse_record_limit(Some("1")).unwrap().into_usize(), 1);
        for raw in ["0", "51", "-1", "ten"] {
            assert!(parse_record_limit(Some(raw)).is_err(), "raw={raw}");
        }
    }
}
