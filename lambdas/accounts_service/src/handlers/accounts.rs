//! Payment Accounts HTTP handlers (`GET/POST /accounts`, `GET/PUT/DELETE /accounts/{id}`).

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rust_decimal::Decimal;

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::{created, no_content, ok},
};
use domain::{
    entities::{
        PaymentAccount, RegisterAccountParams, UpdateAccountParams, derive_current_balance,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountLedgerDeltaReader, AccountSnapshotRepository, EventPublisher, MembershipReader,
        PaymentAccountRepository,
    },
    value_objects::{
        AccountId, AccountName, BankName, CurrencyCode, FamilyId, HexColor, LastFour, MemberId,
        Money, Role, SignedMoney,
    },
};

use super::{parse_numeric_19_4, parse_path_account_id, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{
        AccountResponse, CreateAccountRequest, ListAccountsQuery, ListAccountsResponse,
        UpdateAccountRequest,
    },
};

struct ParsedUpdateFields {
    name: AccountName,
    credit_limit_amount: Option<Decimal>,
    last_four: Option<LastFour>,
    bank_name: Option<BankName>,
    color: Option<HexColor>,
    included_in_budget: bool,
}

/// `POST /accounts` — registers a new payment account (`Permission::ManageOwnAccounts`).
pub async fn post_accounts<R, S, L, M, P>(
    State(state): State<AppState<R, S, L, M, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateAccountRequest>,
) -> Response
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: MembershipReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    match create_account_workflow(&state, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /accounts` — lists visible payment accounts in the caller's active family.
pub async fn get_accounts<R, S, L, M, P>(
    State(state): State<AppState<R, S, L, M, P>>,
    claims: AuthClaims,
    query: Result<Query<ListAccountsQuery>, QueryRejection>,
) -> Response
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: AccountLedgerDeltaReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let include_deleted = match query {
        Ok(Query(q)) => q.include_deleted,
        Err(err) => {
            return ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_QUERY_PARAM",
                err.body_text(),
            )
            .into_response();
        }
    };
    match list_accounts_workflow(&state, &claims, include_deleted).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /accounts/{id}` — returns a single active payment account visible to the caller.
pub async fn get_account<R, S, L, M, P>(
    State(state): State<AppState<R, S, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: AccountLedgerDeltaReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let account_id = match parse_path_account_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match get_account_workflow(&state, &claims, account_id).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /accounts/{id}` — updates mutable metadata on an active payment account.
pub async fn put_account<R, S, L, M, P>(
    State(state): State<AppState<R, S, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateAccountRequest>,
) -> Response
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: AccountSnapshotRepository + Send + Sync + 'static,
    L: AccountLedgerDeltaReader + Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let account_id = match parse_path_account_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match update_account_workflow(&state, &claims, account_id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /accounts/{id}` — soft-deletes an active payment account.
pub async fn delete_account<R, S, L, M, P>(
    State(state): State<AppState<R, S, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
) -> Response
where
    R: PaymentAccountRepository + Send + Sync + 'static,
    S: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
{
    let account_id = match parse_path_account_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match delete_account_workflow(&state, &claims, account_id).await {
        Ok(()) => no_content().into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn create_account_workflow<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    claims: &AuthClaims,
    req: CreateAccountRequest,
) -> Result<AccountResponse, DomainError>
where
    R: PaymentAccountRepository,
    M: MembershipReader,
    P: EventPublisher,
{
    let owner_member_id = req.owner_member_id.unwrap_or(claims.member_id);
    if owner_member_id != claims.member_id && claims.role != Role::Owner {
        return Err(DomainError::InsufficientRole { role: claims.role });
    }
    let params = build_register_params(claims, owner_member_id, req)?;
    verify_assigned_owner(&*state.membership_reader, claims, owner_member_id).await?;

    let (account, events) = PaymentAccount::register(params)?;
    state.repo.insert_new(&account).await?;
    publish_best_effort(&*state.publisher, &events).await;
    Ok(AccountResponse::from(&account))
}

async fn verify_assigned_owner<M: MembershipReader>(
    membership_reader: &M,
    claims: &AuthClaims,
    owner_member_id: MemberId,
) -> Result<(), DomainError> {
    if owner_member_id == claims.member_id {
        return Ok(());
    }
    let active = membership_reader
        .is_active_member(claims.family_id, owner_member_id)
        .await?;
    if !active {
        return Err(DomainError::MemberNotFound {
            member_id: owner_member_id,
        });
    }
    Ok(())
}

fn build_register_params(
    claims: &AuthClaims,
    owner_member_id: MemberId,
    req: CreateAccountRequest,
) -> Result<RegisterAccountParams, DomainError> {
    let name = AccountName::try_new(req.name)?;
    let currency = CurrencyCode::try_new(req.currency)?;
    let opening_balance = parse_opening_balance(req.opening_balance.as_deref(), &currency)?;
    let credit_limit = parse_credit_limit(req.credit_limit.as_deref(), &currency)?;
    let last_four = req.last_four.map(LastFour::try_new).transpose()?;
    let bank_name = req.bank_name.map(BankName::try_new).transpose()?;
    let color = req.color.map(HexColor::try_new).transpose()?;

    Ok(RegisterAccountParams {
        family_id: claims.family_id,
        caller_member_id: claims.member_id,
        caller_role: claims.role,
        caller_permissions: claims.permissions.clone(),
        owner_member_id,
        name,
        kind: req.kind,
        currency,
        opening_balance,
        credit_limit,
        last_four,
        bank_name,
        color,
        included_in_budget: req.included_in_budget,
    })
}

async fn list_accounts_workflow<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    claims: &AuthClaims,
    include_deleted: bool,
) -> Result<ListAccountsResponse, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
{
    let accounts = state
        .repo
        .list_for_family(claims.family_id, include_deleted)
        .await?;
    let mut items = Vec::with_capacity(accounts.len());
    for account in accounts {
        if !account.can_view(claims.member_id, claims.role, &claims.permissions) {
            continue;
        }
        let balance = derive_balance_for_account(state, claims.family_id, &account).await?;
        items.push(AccountResponse::with_current_balance(&account, balance));
    }
    Ok(ListAccountsResponse { items })
}

async fn get_account_workflow<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    claims: &AuthClaims,
    account_id: AccountId,
) -> Result<AccountResponse, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
{
    let account = state
        .repo
        .find_by_id(claims.family_id, account_id)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    account.assert_can_view(claims.member_id, claims.role, &claims.permissions)?;
    if account.is_deleted() {
        return Err(DomainError::AccountDeleted { account_id });
    }
    let balance = derive_balance_for_account(state, claims.family_id, &account).await?;
    Ok(AccountResponse::with_current_balance(&account, balance))
}

async fn update_account_workflow<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    claims: &AuthClaims,
    account_id: AccountId,
    req: UpdateAccountRequest,
) -> Result<AccountResponse, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
    P: EventPublisher,
{
    let fields = parse_update_fields(req)?;
    let updated = state
        .repo
        .update(claims.family_id, account_id, |account| {
            apply_account_update(account, claims, &fields)
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    let balance = derive_balance_for_account(state, claims.family_id, &updated.value).await?;
    Ok(AccountResponse::with_current_balance(&updated.value, balance))
}

async fn delete_account_workflow<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    claims: &AuthClaims,
    account_id: AccountId,
) -> Result<(), DomainError>
where
    R: PaymentAccountRepository,
    P: EventPublisher,
{
    let updated = state
        .repo
        .update(claims.family_id, account_id, |account| {
            let events =
                account.soft_delete(claims.member_id, claims.role, &claims.permissions)?;
            Ok(((), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    Ok(())
}

async fn derive_balance_for_account<R, S, L, M, P>(
    state: &AppState<R, S, L, M, P>,
    family_id: FamilyId,
    account: &PaymentAccount,
) -> Result<SignedMoney, DomainError>
where
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
{
    let latest = state
        .snapshot_repo
        .find_latest(family_id, account.id())
        .await?;
    let after_exclusive = latest
        .as_ref()
        .map(|snap| snap.year_month().end_of_month_utc());
    let movements = state
        .delta_reader
        .list_active_movements_after(family_id, account.id(), after_exclusive, None)
        .await?;
    derive_current_balance(account, latest.as_ref(), &movements)
}

fn apply_account_update(
    account: &mut PaymentAccount,
    claims: &AuthClaims,
    fields: &ParsedUpdateFields,
) -> Result<(PaymentAccount, Vec<DomainEvent>), DomainError> {
    let credit_limit = fields
        .credit_limit_amount
        .map(|amt| Money::new(amt, account.currency().clone()))
        .transpose()?;
    // Cloned per attempt because OCC retries may re-execute this closure.
    let params = UpdateAccountParams {
        caller_member_id: claims.member_id,
        caller_role: claims.role,
        caller_permissions: claims.permissions.clone(),
        name: fields.name.clone(),
        credit_limit,
        last_four: fields.last_four.clone(),
        bank_name: fields.bank_name.clone(),
        color: fields.color.clone(),
        included_in_budget: fields.included_in_budget,
    };
    let events = account.update_details(params)?;
    Ok((account.clone(), events))
}

fn parse_update_fields(req: UpdateAccountRequest) -> Result<ParsedUpdateFields, DomainError> {
    let name = AccountName::try_new(req.name)?;
    let credit_limit_amount = req
        .credit_limit
        .as_deref()
        .map(|raw| parse_numeric_19_4(raw, "credit_limit"))
        .transpose()?;
    let last_four = req.last_four.map(LastFour::try_new).transpose()?;
    let bank_name = req.bank_name.map(BankName::try_new).transpose()?;
    let color = req.color.map(HexColor::try_new).transpose()?;

    Ok(ParsedUpdateFields {
        name,
        credit_limit_amount,
        last_four,
        bank_name,
        color,
        included_in_budget: req.included_in_budget,
    })
}

fn parse_opening_balance(
    raw: Option<&str>,
    currency: &CurrencyCode,
) -> Result<SignedMoney, DomainError> {
    let amount = match raw {
        Some(value) => parse_numeric_19_4(value, "opening_balance")?,
        None => Decimal::ZERO,
    };
    Ok(SignedMoney::new(amount, currency.clone()))
}

fn parse_credit_limit(
    raw: Option<&str>,
    currency: &CurrencyCode,
) -> Result<Option<Money>, DomainError> {
    raw.map(|value| {
        let amount = parse_numeric_19_4(value, "credit_limit")?;
        Money::new(amount, currency.clone())
    })
    .transpose()
}
