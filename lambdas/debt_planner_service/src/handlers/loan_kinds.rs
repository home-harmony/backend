//! Loan Kinds HTTP handlers (`GET/POST /loan-kinds`, `PUT/DELETE /loan-kinds/{id}`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, no_content, ok},
};
use domain::{
    debt::{LoanKind, LoanKindName, LoanKindRepository},
    errors::DomainError,
    shared_kernel::{EventPublisher, LoanKindId},
};

use super::{parse_path_loan_kind_id, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{
        CreateLoanKindRequest, ListLoanKindsQuery, ListLoanKindsResponse, LoanKindResponse,
        UpdateLoanKindRequest,
    },
};

/// `GET /loan-kinds` — lists system standard and family custom loan kinds (`ViewLoans`).
pub async fn get_loan_kinds<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    query: Result<Query<ListLoanKindsQuery>, QueryRejection>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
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
    match list_loan_kinds_workflow(&*state.loan_kind_repo, &claims, params).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /loan-kinds` — creates a custom family loan kind (`ManageLoans`).
pub async fn post_loan_kinds<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateLoanKindRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    match create_loan_kind_workflow(&state, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /loan-kinds/{id}` — renames a custom family loan kind (`ManageLoans`).
pub async fn put_loan_kind<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateLoanKindRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_kind_id = match parse_path_loan_kind_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match rename_loan_kind_workflow(&state, &claims, loan_kind_id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /loan-kinds/{id}` — soft-deletes a custom family loan kind (`ManageLoans`).
pub async fn delete_loan_kind<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_kind_id = match parse_path_loan_kind_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match delete_loan_kind_workflow(&state, &claims, loan_kind_id).await {
        Ok(()) => no_content().into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn list_loan_kinds_workflow<K: LoanKindRepository>(
    repo: &K,
    claims: &AuthClaims,
    query: ListLoanKindsQuery,
) -> Result<ListLoanKindsResponse, DomainError> {
    let kinds = repo
        .list_for_family(claims.family_id, query.include_deleted)
        .await?;
    let items = kinds.iter().map(LoanKindResponse::from).collect();
    Ok(ListLoanKindsResponse { items })
}

async fn create_loan_kind_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    req: CreateLoanKindRequest,
) -> Result<LoanKindResponse, DomainError>
where
    K: LoanKindRepository,
    P: EventPublisher,
{
    let name = LoanKindName::try_new(req.name)?;
    let (kind, events) = LoanKind::create_custom(claims.family_id, claims.actor(), name)?;
    state.loan_kind_repo.insert_new(&kind).await?;
    publish_best_effort(&*state.publisher, &events).await;
    Ok(LoanKindResponse::from(&kind))
}

async fn rename_loan_kind_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_kind_id: LoanKindId,
    req: UpdateLoanKindRequest,
) -> Result<LoanKindResponse, DomainError>
where
    K: LoanKindRepository,
    P: EventPublisher,
{
    let new_name = LoanKindName::try_new(req.name)?;
    let updated = state
        .loan_kind_repo
        .update(claims.family_id, loan_kind_id, |kind| {
            // Cloned per attempt because OCC retries may re-execute this closure.
            let events = kind.rename(claims.actor(), new_name.clone())?;
            Ok((LoanKindResponse::from(&*kind), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(updated.value)
}

async fn delete_loan_kind_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_kind_id: LoanKindId,
) -> Result<(), DomainError>
where
    K: LoanKindRepository,
    P: EventPublisher,
{
    let updated = state
        .loan_kind_repo
        .update(claims.family_id, loan_kind_id, |kind| {
            let events = kind.soft_delete(claims.actor())?;
            Ok(((), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(())
}
