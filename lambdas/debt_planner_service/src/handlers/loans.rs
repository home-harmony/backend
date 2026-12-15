//! Loans registry HTTP handlers (`GET/POST /loans`, `GET/PUT/DELETE /loans/{id}`,
//! `POST /loans/{id}/link`, `POST /loans/{id}/unlink`).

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
        AnnualInterestRate, DebtError, LINKABLE_LOAN_KIND_CODE, LenderName,
        LinkedAccountBalanceReader, LinkedObligationsReader, Loan, LoanKind, LoanKindRepository,
        LoanName, LoanRepository, LoanWithKind, RegisterLoanParams, UpdateLoanParams,
        apply_linked_balances, derive_linked_balance,
    },
    errors::DomainError,
    shared_kernel::{AccountId, EventPublisher, LoanId, LoanKindId},
};

use super::{parse_path_loan_id, parse_positive_money, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{
        CreateLoanRequest, LinkLoanRequest, ListLoansQuery, ListLoansResponse, LoanDetailResponse,
        LoanResponse, UpdateLoanRequest,
    },
};

/// `GET /loans` — lists family loans (`ViewLoans`); linked loans carry their derived balance.
pub async fn get_loans<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    query: Result<Query<ListLoansQuery>, QueryRejection>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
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
    match list_loans_workflow(
        &*state.loan_repo,
        &*state.obligations_reader,
        &claims,
        params,
    )
    .await
    {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /loans` — registers a new loan, linked to a card when `linked_account_id` is given
/// (`ManageLoans`; `LN-57`).
pub async fn post_loans<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateLoanRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    // Without a link the balance is an input (`LN-01`): keep answering a missing field the
    // way serde did before the field became optional.
    if req.linked_account_id.is_none() && req.current_balance.is_none() {
        return invalid_json("missing field `current_balance`");
    }
    match create_loan_workflow(&state, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /loans/{id}` — loads loan details (`ViewLoans`; `410 LOAN_DELETED` if soft-deleted).
pub async fn get_loan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match get_loan_workflow(
        &*state.loan_repo,
        &*state.obligations_reader,
        &claims,
        loan_id,
    )
    .await
    {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /loans/{id}` — updates mutable loan details (`ManageLoans`).
pub async fn put_loan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateLoanRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    if req.current_balance.is_some() {
        // An unlinked loan's balance changes only through payments: `current_balance` stays an
        // unknown field for it (`400`); a linked loan answers `422` from the domain.
        match is_linked(&*state.loan_repo, &claims, loan_id).await {
            Ok(true) => {}
            Ok(false) => return invalid_json("unknown field `current_balance`"),
            Err(err) => return domain_error_response(err),
        }
    }
    match update_loan_workflow(&state, &claims, loan_id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /loans/{id}` — soft-deletes an active loan (`ManageLoans`).
pub async fn delete_loan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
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
    match delete_loan_workflow(&state, &claims, loan_id).await {
        Ok(()) => no_content().into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /loans/{id}/link` — links a loan of the system `credit_card` kind to a card account
/// (`ManageLoans`; `LN-22`, `LN-23`).
pub async fn post_link_loan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<LinkLoanRequest>,
) -> Response
where
    K: LoanKindRepository + Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match link_loan_workflow(&state, &claims, loan_id, req.account_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /loans/{id}/unlink` — unlinks a loan, freezing its balance at the derived value
/// (`ManageLoans`; `LN-27`).
pub async fn post_unlink_loan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let loan_id = match parse_path_loan_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match unlink_loan_workflow(&state, &claims, loan_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

fn invalid_json(detail: &str) -> Response {
    ApiError::problem(StatusCode::BAD_REQUEST, "INVALID_JSON", detail).into_response()
}

async fn list_loans_workflow<L, O>(
    repo: &L,
    obligations_reader: &O,
    claims: &AuthClaims,
    query: ListLoansQuery,
) -> Result<ListLoansResponse, DomainError>
where
    L: LoanRepository + LinkedAccountBalanceReader,
    O: LinkedObligationsReader,
{
    let mut rows = repo
        .list_for_family(claims.family_id, query.include_deleted)
        .await?;
    let mut loans: Vec<&mut Loan> = rows.iter_mut().map(|pair| &mut pair.loan).collect();
    apply_linked_balances(repo, claims.family_id, &mut loans).await?;
    let counts = obligations_reader
        .linked_insurance_counts(claims.family_id)
        .await?;
    let items = rows
        .iter()
        .map(|pair| {
            let count = counts.get(&pair.loan.id()).copied().unwrap_or(0);
            LoanResponse::from_with_kind(pair, count)
        })
        .collect();
    Ok(ListLoansResponse { items })
}

async fn get_loan_workflow<L, O>(
    repo: &L,
    obligations_reader: &O,
    claims: &AuthClaims,
    loan_id: LoanId,
) -> Result<LoanDetailResponse, DomainError>
where
    L: LoanRepository + LinkedAccountBalanceReader,
    O: LinkedObligationsReader,
{
    let mut pair = find_loan(repo, claims, loan_id).await?;
    pair.loan.ensure_active()?;
    apply_linked_balances(repo, claims.family_id, &mut [&mut pair.loan]).await?;
    let count = linked_insurance_count_for(obligations_reader, claims.family_id, loan_id).await?;
    LoanDetailResponse::from_with_kind(&pair, count)
}

async fn create_loan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    req: CreateLoanRequest,
) -> Result<LoanResponse, DomainError>
where
    K: LoanKindRepository,
    L: LoanRepository + LinkedAccountBalanceReader,
    P: EventPublisher,
{
    let loan_kind_id = req.loan_kind_id;
    let linked_account_id = req.linked_account_id;
    let params = build_register_params(claims, req)?;
    let kind = find_visible_kind(&*state.loan_kind_repo, claims, loan_kind_id).await?;
    let now = Utc::now();
    let (mut loan, events) = match linked_account_id {
        Some(account_id) => {
            state
                .loan_repo
                .register_linked(claims.family_id, account_id, |card| {
                    // Cloned per attempt because OCC retries may re-execute this closure.
                    Loan::register_linked_at(params.clone(), &kind, card, now)
                })
                .await?
        }
        None => {
            let registered = Loan::register_at(params, &kind, now)?;
            state.loan_repo.insert_new(&registered.0).await?;
            registered
        }
    };
    publish_best_effort(&*state.publisher, &events).await;
    apply_linked_balances(&*state.loan_repo, claims.family_id, &mut [&mut loan]).await?;
    Ok(LoanResponse::new(&loan, kind.name().clone(), 0))
}

async fn update_loan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
    req: UpdateLoanRequest,
) -> Result<LoanResponse, DomainError>
where
    K: LoanKindRepository,
    L: LoanRepository + LinkedAccountBalanceReader,
    O: LinkedObligationsReader,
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
            Ok((loan.clone(), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    let mut loan = updated.value;
    apply_linked_balances(&*state.loan_repo, claims.family_id, &mut [&mut loan]).await?;
    let count =
        linked_insurance_count_for(&*state.obligations_reader, claims.family_id, loan_id).await?;
    Ok(LoanResponse::new(&loan, kind.name().clone(), count))
}

async fn delete_loan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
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

async fn link_loan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
    account_id: AccountId,
) -> Result<LoanResponse, DomainError>
where
    K: LoanKindRepository,
    L: LoanRepository + LinkedAccountBalanceReader,
    O: LinkedObligationsReader,
    P: EventPublisher,
{
    let kind = find_linkable_kind(&*state.loan_kind_repo, claims).await?;
    let now = Utc::now();
    let updated = state
        .loan_repo
        .link_account(claims.family_id, loan_id, account_id, |loan, card| {
            if loan.loan_kind_id() != kind.id() {
                // `LN-22` (d): only a loan of the system `credit_card` kind can be linked.
                loan.ensure_active()?;
                return Err(DomainError::Debt(DebtError::LoanKindNotLinkable {
                    loan_kind_id: loan.loan_kind_id(),
                }));
            }
            loan.link_account_at(claims.actor(), &kind, card, now)
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    let mut loan = updated.value;
    apply_linked_balances(&*state.loan_repo, claims.family_id, &mut [&mut loan]).await?;
    let count =
        linked_insurance_count_for(&*state.obligations_reader, claims.family_id, loan_id).await?;
    Ok(LoanResponse::new(&loan, kind.name().clone(), count))
}

async fn unlink_loan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    loan_id: LoanId,
) -> Result<LoanResponse, DomainError>
where
    L: LoanRepository + LinkedAccountBalanceReader,
    O: LinkedObligationsReader,
    P: EventPublisher,
{
    let pair = find_loan(&*state.loan_repo, claims, loan_id).await?;
    pair.loan.ensure_active()?;
    let card_id = pair
        .loan
        .linked_account_id()
        .ok_or(DomainError::Debt(DebtError::LoanNotLinked { loan_id }))?;
    let balances = state
        .loan_repo
        .read_card_balances(claims.family_id, &[card_id])
        .await?;
    let (_, card_balance) = balances.into_iter().find(|(id, _)| *id == card_id).ok_or(
        DomainError::AccountNotFound {
            account_id: card_id,
        },
    )?;
    let derived = derive_linked_balance(&card_balance)?;
    let now = Utc::now();
    let updated = state
        .loan_repo
        .update(claims.family_id, loan_id, |loan| {
            if let Some(current) = loan.linked_account_id()
                && current != card_id
            {
                return Err(DomainError::InvariantViolation {
                    message: format!("Loan {loan_id} was re-linked during unlink"),
                });
            }
            let events = loan.unlink_account_at(claims.actor(), derived.clone(), now)?;
            Ok((loan.clone(), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    let count =
        linked_insurance_count_for(&*state.obligations_reader, claims.family_id, loan_id).await?;
    Ok(LoanResponse::new(
        &updated.value,
        pair.loan_kind_name,
        count,
    ))
}

async fn linked_insurance_count_for<O: LinkedObligationsReader>(
    reader: &O,
    family_id: domain::shared_kernel::FamilyId,
    loan_id: LoanId,
) -> Result<u32, DomainError> {
    let counts = reader.linked_insurance_counts(family_id).await?;
    Ok(counts.get(&loan_id).copied().unwrap_or(0))
}

async fn find_loan<L: LoanRepository>(
    repo: &L,
    claims: &AuthClaims,
    loan_id: LoanId,
) -> Result<LoanWithKind, DomainError> {
    repo.find_by_id(claims.family_id, loan_id)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
}

async fn is_linked<L: LoanRepository>(
    repo: &L,
    claims: &AuthClaims,
    loan_id: LoanId,
) -> Result<bool, DomainError> {
    let pair = find_loan(repo, claims, loan_id).await?;
    Ok(pair.loan.linked_account_id().is_some())
}

async fn find_visible_kind<K: LoanKindRepository>(
    repo: &K,
    claims: &AuthClaims,
    loan_kind_id: LoanKindId,
) -> Result<LoanKind, DomainError> {
    repo.find_visible_by_id(claims.family_id, loan_kind_id)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanKindNotFound {
            loan_kind_id,
        }))
}

/// The seeded system `credit_card` kind, the only kind a loan can be linked under (`LN-22`).
async fn find_linkable_kind<K: LoanKindRepository>(
    repo: &K,
    claims: &AuthClaims,
) -> Result<LoanKind, DomainError> {
    repo.list_for_family(claims.family_id, false)
        .await?
        .into_iter()
        .find(|kind| kind.is_system() && kind.code() == LINKABLE_LOAN_KIND_CODE)
        .ok_or_else(|| DomainError::Internal {
            message: format!("System loan kind `{LINKABLE_LOAN_KIND_CODE}` is not seeded"),
        })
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
        current_balance: req
            .current_balance
            .as_ref()
            .map(|balance| parse_positive_money(balance, "current_balance"))
            .transpose()?,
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
        current_balance: req
            .current_balance
            .as_ref()
            .map(|balance| parse_positive_money(balance, "current_balance"))
            .transpose()?,
    })
}
