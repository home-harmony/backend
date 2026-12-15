//! Loan payment HTTP handlers (`POST /loans/{id}/payments`, `GET /loans/{id}/payments`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{NaiveTime, Utc};

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, ok},
};
use domain::{
    debt::{
        DebtError, LoanPayment, LoanPaymentIdempotencyPayload, LoanPaymentListFilter,
        LoanRepository, RecordLoanPaymentOutcome, RecordLoanPaymentParams,
    },
    errors::DomainError,
    shared_kernel::{EventPublisher, LoanId, LoanPaymentId},
};
use infrastructure::db::pagination::{Page, PageCursor, PageLimit};

use super::{
    parse_non_negative_money, parse_path_loan_id, parse_path_loan_payment_id, parse_positive_money,
    publish_best_effort,
};
use crate::{
    app_state::AppState,
    dto::{ListLoanPaymentsQuery, LoanPaymentResponse, RecordLoanPaymentRequest},
};

const MAX_PAYMENT_FETCH_LIMIT: u32 = 51;

struct ParsedPaymentsQuery {
    filter: LoanPaymentListFilter,
    limit: PageLimit,
}

/// `POST /loans/{id}/payments` — records an idempotent payment (`ViewLoans` + payer ledger rights).
pub async fn post_loan_payment<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<RecordLoanPaymentRequest>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match record_payment_workflow(&state, &claims, loan_id, req).await {
        Ok((StatusCode::CREATED, resp)) => created(resp).into_response(),
        Ok((_, resp)) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /loans/{id}/payments` — lists payments for `loan_id` using keyset pagination (`ViewLoans`).
pub async fn get_loan_payments<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    query: Result<Query<ListLoanPaymentsQuery>, QueryRejection>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parsed = match parse_payments_query(query) {
        Ok(parsed) => parsed,
        Err(err) => return err.into_response(),
    };
    match list_payments_workflow(&*state.loan_repo, &claims, loan_id, parsed).await {
        Ok(page) => ok(page).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /loans/{id}/payments/{payment_id}/reverse` — reverses the latest non-reversed payment
/// (`ViewLoans` + payer ledger rights).
pub async fn post_reverse_loan_payment<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path((raw_loan_id, raw_payment_id)): Path<(String, String)>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_loan_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let payment_id = match parse_path_loan_payment_id(&raw_payment_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match reverse_payment_workflow(&state, &claims, loan_id, payment_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn reverse_payment_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
    payment_id: LoanPaymentId,
) -> Result<LoanPaymentResponse, DomainError>
where
    L: LoanRepository,
    P: EventPublisher,
{
    let actor = claims.actor();
    // `IMP-14`: one clock reading per request, reused across OCC retries.
    let now = Utc::now();
    let (payment, events) = state
        .loan_repo
        .reverse_payment(
            claims.family_id,
            loan_id,
            payment_id,
            move |loan, payment, latest_id, payer| {
                loan.reverse_latest_payment_at(actor, payment, latest_id, payer, now)
            },
        )
        .await?;
    publish_best_effort(&*state.publisher, &events).await;
    Ok(LoanPaymentResponse::from(&payment))
}

async fn record_payment_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
    req: RecordLoanPaymentRequest,
) -> Result<(StatusCode, LoanPaymentResponse), DomainError>
where
    L: LoanRepository,
    P: EventPublisher,
{
    let source_account_id = req.source_account_id;
    let idempotency_key = req.idempotency_key;
    let (expected, params) = build_payment_attempt(claims, loan_id, req)?;
    // `IMP-14`: one clock reading per request, reused across OCC retries.
    let now = Utc::now();
    let (outcome, events) = state
        .loan_repo
        .record_payment(
            claims.family_id,
            loan_id,
            source_account_id,
            idempotency_key,
            &expected,
            move |loan, payer, linked_card, latest_paid_date| match linked_card {
                // `LN-26`: a payment on a linked loan is a card repayment into the card.
                Some(card) => loan.record_linked_payment_at(
                    params.clone(),
                    payer,
                    card,
                    latest_paid_date,
                    now,
                ),
                None => loan.record_payment_at(params.clone(), payer, latest_paid_date, now),
            },
        )
        .await?;

    match outcome {
        RecordLoanPaymentOutcome::Created(payment) => {
            publish_best_effort(&*state.publisher, &events).await;
            Ok((StatusCode::CREATED, LoanPaymentResponse::from(&payment)))
        }
        RecordLoanPaymentOutcome::Replayed(payment) => {
            Ok((StatusCode::OK, LoanPaymentResponse::from(&payment)))
        }
    }
}

fn build_payment_attempt(
    claims: &AuthClaims,
    loan_id: LoanId,
    req: RecordLoanPaymentRequest,
) -> Result<(LoanPaymentIdempotencyPayload, RecordLoanPaymentParams), DomainError> {
    let amount = parse_positive_money(&req.amount, "amount")?;
    let principal_portion = parse_non_negative_money(&req.principal_portion, "principal_portion")?;
    let interest_portion = parse_non_negative_money(&req.interest_portion, "interest_portion")?;
    let source_amount = req
        .source_amount
        .as_ref()
        .map(|money| parse_positive_money(money, "source_amount"))
        .transpose()?;
    let expected = LoanPaymentIdempotencyPayload {
        loan_id,
        recorded_by: claims.member_id,
        source_account_id: req.source_account_id,
        paid_date: req.paid_date,
        amount: amount.clone(),
        source_amount: source_amount.clone(),
        principal_portion: principal_portion.clone(),
        interest_portion: interest_portion.clone(),
        purpose: req.purpose,
    };
    let params = RecordLoanPaymentParams {
        actor: claims.actor(),
        paid_date: req.paid_date,
        amount,
        principal_portion,
        interest_portion,
        purpose: req.purpose,
        idempotency_key: req.idempotency_key,
        source_amount,
    };
    Ok((expected, params))
}

async fn list_payments_workflow<L: LoanRepository>(
    repo: &L,
    claims: &AuthClaims,
    loan_id: LoanId,
    parsed: ParsedPaymentsQuery,
) -> Result<Page<LoanPaymentResponse>, DomainError> {
    let pair = repo
        .find_by_id(claims.family_id, loan_id)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
    pair.loan.ensure_active()?;

    let rows = repo
        .list_payments_keyset(claims.family_id, loan_id, &parsed.filter)
        .await?;
    Ok(build_payment_page(rows, parsed.limit))
}

fn build_payment_page(rows: Vec<LoanPayment>, limit: PageLimit) -> Page<LoanPaymentResponse> {
    let page = Page::from_limited_query_result(rows, limit, |payment| {
        (
            payment.paid_date().and_time(NaiveTime::MIN).and_utc(),
            payment.id().into_inner(),
        )
    });
    let items = page.items.iter().map(LoanPaymentResponse::from).collect();
    Page {
        items,
        next_cursor: page.next_cursor,
        has_more: page.has_more,
    }
}

fn parse_payments_query(
    query: Result<Query<ListLoanPaymentsQuery>, QueryRejection>,
) -> Result<ParsedPaymentsQuery, ApiError> {
    let Query(raw) = query.map_err(|err| {
        ApiError::problem(
            StatusCode::BAD_REQUEST,
            "INVALID_QUERY_PARAM",
            err.body_text(),
        )
    })?;
    let cursor = raw
        .cursor
        .as_deref()
        .map(parse_payment_cursor)
        .transpose()?;
    let limit = parse_payment_limit(raw.limit.as_deref())?;
    let fetch_limit =
        u32::try_from(limit.query_limit_plus_one()).unwrap_or(MAX_PAYMENT_FETCH_LIMIT);
    Ok(ParsedPaymentsQuery {
        filter: LoanPaymentListFilter {
            cursor,
            fetch_limit,
        },
        limit,
    })
}

fn parse_payment_cursor(raw: &str) -> Result<(chrono::NaiveDate, LoanPaymentId), ApiError> {
    let cursor = PageCursor::decode(raw).map_err(|_| invalid_cursor())?;
    if cursor.timestamp.time() != NaiveTime::MIN {
        return Err(invalid_cursor());
    }
    let id = LoanPaymentId::try_from_uuid(cursor.id).map_err(|_| invalid_cursor())?;
    Ok((cursor.timestamp.date_naive(), id))
}

fn parse_payment_limit(raw: Option<&str>) -> Result<PageLimit, ApiError> {
    let Some(value) = raw else {
        return Ok(PageLimit::default());
    };
    let parsed = value.parse::<u32>().map_err(|_| invalid_page_limit())?;
    PageLimit::try_new(parsed).map_err(|_| invalid_page_limit())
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
