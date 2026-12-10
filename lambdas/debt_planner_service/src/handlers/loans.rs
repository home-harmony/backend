//! Loans registry HTTP handlers (`GET/POST /loans`, `GET/PUT/DELETE /loans/{id}`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, no_content, ok},
};
use domain::{
    debt::{
        AnnualInterestRate, LenderName, Loan, LoanKind, LoanKindRepository, LoanName,
        LoanRepository, RegisterLoanParams, UpdateLoanParams,
    },
    errors::DomainError,
    shared_kernel::{EventPublisher, LoanId, LoanKindId},
};

use super::{parse_path_loan_id, parse_positive_money, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{
        CreateLoanRequest, ListLoansQuery, ListLoansResponse, LoanDetailResponse, LoanResponse,
        UpdateLoanRequest,
    },
};

/// `GET /loans` — lists family loans (`ViewLoans`).
pub async fn get_loans<K, L, M, E, O, P>(
    State(state): State<AppState<K, L, M, E, O, P>>,
    claims: AuthClaims,
    query: Result<Query<ListLoansQuery>, QueryRejection>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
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
    match list_loans_workflow(&*state.loan_repo, &claims, params).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /loans` — registers a new loan (`ManageLoans`).
pub async fn post_loans<K, L, M, E, O, P>(
    State(state): State<AppState<K, L, M, E, O, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateLoanRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    match create_loan_workflow(&state, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /loans/{id}` — loads loan details (`ViewLoans`; `410 LOAN_DELETED` if soft-deleted).
pub async fn get_loan<K, L, M, E, O, P>(
    State(state): State<AppState<K, L, M, E, O, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match get_loan_workflow(&*state.loan_repo, &claims, loan_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /loans/{id}` — updates mutable loan details (`ManageLoans`).
pub async fn put_loan<K, L, M, E, O, P>(
    State(state): State<AppState<K, L, M, E, O, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateLoanRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match update_loan_workflow(&state, &claims, loan_id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /loans/{id}` — soft-deletes an active loan (`ManageLoans`).
pub async fn delete_loan<K, L, M, E, O, P>(
    State(state): State<AppState<K, L, M, E, O, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match delete_loan_workflow(&state, &claims, loan_id).await {
        Ok(()) => no_content().into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn list_loans_workflow<L: LoanRepository>(
    repo: &L,
    claims: &AuthClaims,
    query: ListLoansQuery,
) -> Result<ListLoansResponse, DomainError> {
    let rows = repo
        .list_for_family(claims.family_id, query.include_deleted)
        .await?;
    let items = rows.iter().map(LoanResponse::from_with_kind).collect();
    Ok(ListLoansResponse { items })
}

async fn get_loan_workflow<L: LoanRepository>(
    repo: &L,
    claims: &AuthClaims,
    loan_id: LoanId,
) -> Result<LoanDetailResponse, DomainError> {
    let pair = repo
        .find_by_id(claims.family_id, loan_id)
        .await?
        .ok_or(DomainError::LoanNotFound { loan_id })?;
    pair.loan.ensure_active()?;
    LoanDetailResponse::from_with_kind(&pair)
}

async fn create_loan_workflow<K, L, M, E, O, P>(
    state: &AppState<K, L, M, E, O, P>,
    claims: &AuthClaims,
    req: CreateLoanRequest,
) -> Result<LoanResponse, DomainError>
where
    K: LoanKindRepository,
    L: LoanRepository,
    P: EventPublisher,
{
    let loan_kind_id = req.loan_kind_id;
    let params = build_register_params(claims, req)?;
    let kind = find_visible_kind(&*state.loan_kind_repo, claims, loan_kind_id).await?;
    let (loan, events) = Loan::register_at(params, &kind, Utc::now())?;
    state.loan_repo.insert_new(&loan).await?;
    publish_best_effort(&*state.publisher, &events).await;
    Ok(LoanResponse::new(&loan, kind.name().clone()))
}

async fn update_loan_workflow<K, L, M, E, O, P>(
    state: &AppState<K, L, M, E, O, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
    req: UpdateLoanRequest,
) -> Result<LoanResponse, DomainError>
where
    K: LoanKindRepository,
    L: LoanRepository,
    P: EventPublisher,
{
    let loan_kind_id = req.loan_kind_id;
    let params = build_update_params(claims, req)?;
    let kind = find_visible_kind(&*state.loan_kind_repo, claims, loan_kind_id).await?;
    let now = Utc::now();
    let updated = state
        .loan_repo
        .update(claims.family_id, loan_id, |loan| {
            // Cloned per attempt because OCC retries may re-execute this closure.
            let events = loan.update_at(params.clone(), &kind, now)?;
            Ok((LoanResponse::new(&*loan, kind.name().clone()), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(updated.value)
}

async fn delete_loan_workflow<K, L, M, E, O, P>(
    state: &AppState<K, L, M, E, O, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
) -> Result<(), DomainError>
where
    L: LoanRepository,
    P: EventPublisher,
{
    let now = Utc::now();
    let updated = state
        .loan_repo
        .update(claims.family_id, loan_id, |loan| {
            let events = loan.soft_delete_at(claims.actor(), now)?;
            Ok(((), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(())
}

async fn find_visible_kind<K: LoanKindRepository>(
    repo: &K,
    claims: &AuthClaims,
    loan_kind_id: LoanKindId,
) -> Result<LoanKind, DomainError> {
    repo.find_visible_by_id(claims.family_id, loan_kind_id)
        .await?
        .ok_or(DomainError::LoanKindNotFound { loan_kind_id })
}

fn build_register_params(
    claims: &AuthClaims,
    req: CreateLoanRequest,
) -> Result<RegisterLoanParams, DomainError> {
    Ok(RegisterLoanParams {
        family_id: claims.family_id,
        actor: claims.actor(),
        name: LoanName::try_new(req.name)?,
        lender: req.lender.map(LenderName::try_new).transpose()?,
        principal: parse_positive_money(&req.principal, "principal")?,
        current_balance: parse_positive_money(&req.current_balance, "current_balance")?,
        annual_interest_rate: AnnualInterestRate::from_percent_str(
            &req.annual_interest_rate_percent,
        )?,
        monthly_payment: parse_positive_money(&req.monthly_payment, "monthly_payment")?,
        next_payment_date: req.next_payment_date,
        payment_due_day: req.payment_due_day,
        opened_date: req.opened_date,
        expected_payoff_date: req.expected_payoff_date,
    })
}

fn build_update_params(
    claims: &AuthClaims,
    req: UpdateLoanRequest,
) -> Result<UpdateLoanParams, DomainError> {
    Ok(UpdateLoanParams {
        actor: claims.actor(),
        name: LoanName::try_new(req.name)?,
        lender: req.lender.map(LenderName::try_new).transpose()?,
        annual_interest_rate: AnnualInterestRate::from_percent_str(
            &req.annual_interest_rate_percent,
        )?,
        monthly_payment: parse_positive_money(&req.monthly_payment, "monthly_payment")?,
        next_payment_date: req.next_payment_date,
        payment_due_day: req.payment_due_day,
        expected_payoff_date: req.expected_payoff_date,
        status: req.status,
    })
}
