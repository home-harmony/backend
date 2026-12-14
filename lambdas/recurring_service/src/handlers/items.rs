//! Recurring payment registry handlers (`GET/POST /recurring`, `GET/PUT/DELETE /recurring/{id}`).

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
    errors::DomainError,
    ledger::{AccountAccess, AccountAccessReader, Category, CategoryRepository},
    recurring::{
        LinkedLoanView, LoanLinkReader, PaymentFrequency, RecurringError, RecurringListFilter,
        RecurringPayment, RecurringPaymentInput, RecurringPaymentRepository, RecurringRefs,
        Schedule, UpdateRecurringPaymentInput,
    },
    shared_kernel::{AccountId, CategoryId, EventPublisher, FamilyId, LoanId, RecurringPaymentId},
};

use super::{parse_path_recurring_payment_id, parse_signed_money, publish_best_effort};
use crate::{
    app_state::AppState,
    dto::{
        CreateRecurringPaymentRequest, ListRecurringQuery, ListRecurringResponse,
        RecurringPaymentResponse, UpdateRecurringPaymentRequest,
    },
};

/// `GET /recurring` — lists the family's items (`ViewRecurring`; `RC-15`).
pub async fn get_recurring_payments<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    query: Result<Query<ListRecurringQuery>, QueryRejection>,
) -> Response
where
    R: RecurringPaymentRepository + 'static,
    A: Send + Sync + 'static,
    C: Send + Sync + 'static,
    L: Send + Sync + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let Query(params) = match query {
        Ok(query) => query,
        Err(err) => {
            return ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_QUERY_PARAM",
                err.body_text(),
            )
            .into_response();
        }
    };
    let filter = RecurringListFilter {
        include_inactive: params.include_inactive,
        linked_loan_id: params.linked_loan_id,
    };
    match list_workflow(&*state.recurring_repo, claims.family_id, filter).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /recurring` — registers an item (`ManageRecurring`; `RC-01..07`, `RC-16`). No event.
pub async fn post_recurring_payment<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<CreateRecurringPaymentRequest>,
) -> Response
where
    R: RecurringPaymentRepository + 'static,
    A: AccountAccessReader + 'static,
    C: CategoryRepository + 'static,
    L: LoanLinkReader + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    match create_workflow(&state, &claims, req).await {
        Ok(resp) => created(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /recurring/{id}` — one item (`ViewRecurring`); soft-deleted is not found (`RC-13`).
pub async fn get_recurring_payment<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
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
    let result = load_live_item(&*state.recurring_repo, claims.family_id, id)
        .await
        .and_then(|item| RecurringPaymentResponse::try_from_item(&item));
    match result {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /recurring/{id}` — replaces the editable fields and `is_active` (`ManageRecurring`;
/// `RC-10..12`). No event.
pub async fn put_recurring_payment<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
    ApiJson(req): ApiJson<UpdateRecurringPaymentRequest>,
) -> Response
where
    R: RecurringPaymentRepository + 'static,
    A: AccountAccessReader + 'static,
    C: CategoryRepository + 'static,
    L: LoanLinkReader + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + 'static,
{
    let id = match parse_path_recurring_payment_id(&raw_id) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match update_workflow(&state, &claims, id, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `DELETE /recurring/{id}` — soft-deletes an item, keeping its records (`ManageRecurring`;
/// `RC-13`). No event.
pub async fn delete_recurring_payment<R, A, C, L, M, P>(
    State(state): State<AppState<R, A, C, L, M, P>>,
    claims: AuthClaims,
    Path(raw_id): Path<String>,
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
    let actor = claims.actor();
    let now = state.now();
    let result = state
        .recurring_repo
        .update(claims.family_id, id, move |item| {
            item.soft_delete_at(actor, now).map(|events| ((), events))
        })
        .await;
    match result {
        Ok(updated) => {
            publish_best_effort(&*state.publisher, &updated.events).await;
            no_content().into_response()
        }
        Err(err) => domain_error_response(err),
    }
}

/// The item `id` of `family_id`; missing and soft-deleted are both "not found" (`RC-13`, `RC-14`).
pub(super) async fn load_live_item<R: RecurringPaymentRepository>(
    repo: &R,
    family_id: FamilyId,
    id: RecurringPaymentId,
) -> Result<RecurringPayment, DomainError> {
    let item =
        repo.find_by_id(family_id, id)
            .await?
            .ok_or(RecurringError::RecurringPaymentNotFound {
                recurring_payment_id: id,
            })?;
    item.ensure_not_deleted()?;
    Ok(item)
}

async fn list_workflow<R: RecurringPaymentRepository>(
    repo: &R,
    family_id: FamilyId,
    filter: RecurringListFilter,
) -> Result<ListRecurringResponse, DomainError> {
    let items = repo
        .list_for_family(family_id, filter)
        .await?
        .iter()
        .map(RecurringPaymentResponse::try_from_item)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ListRecurringResponse { items })
}

async fn create_workflow<R, A, C, L, M, P>(
    state: &AppState<R, A, C, L, M, P>,
    claims: &AuthClaims,
    req: CreateRecurringPaymentRequest,
) -> Result<RecurringPaymentResponse, DomainError>
where
    R: RecurringPaymentRepository,
    A: AccountAccessReader,
    C: CategoryRepository,
    L: LoanLinkReader,
{
    let input = build_input(InputFields {
        name: req.name,
        kind: req.kind,
        amount: &req.amount,
        is_variable_amount: req.is_variable_amount,
        frequency: &req.frequency,
        frequency_config: req.frequency_config,
        payment_account_id: req.payment_account_id,
        category_id: req.category_id,
        linked_loan_id: req.linked_loan_id,
        notes: req.notes,
    })?;
    let lookups = Lookups::load(state, claims.family_id, &input).await?;
    let now = state.now();
    let (item, events) = RecurringPayment::register_at(
        claims.family_id,
        claims.actor(),
        input,
        lookups.refs(),
        now,
    )?;
    state.recurring_repo.insert_new(&item).await?;
    debug_assert!(events.is_empty(), "registration emits no event (RC-01)");
    RecurringPaymentResponse::try_from_item(&item)
}

async fn update_workflow<R, A, C, L, M, P>(
    state: &AppState<R, A, C, L, M, P>,
    claims: &AuthClaims,
    id: RecurringPaymentId,
    req: UpdateRecurringPaymentRequest,
) -> Result<RecurringPaymentResponse, DomainError>
where
    R: RecurringPaymentRepository,
    A: AccountAccessReader,
    C: CategoryRepository,
    L: LoanLinkReader,
    P: EventPublisher,
{
    let fields = build_input(InputFields {
        name: req.name,
        kind: req.kind,
        amount: &req.amount,
        is_variable_amount: req.is_variable_amount,
        frequency: &req.frequency,
        frequency_config: req.frequency_config,
        payment_account_id: req.payment_account_id,
        category_id: req.category_id,
        linked_loan_id: req.linked_loan_id,
        notes: req.notes,
    })?;
    // References are looked up up front; the aggregate validates them only when they change
    // (`RC-12`), so an unchanged soft-deleted account or category does not block an edit.
    let lookups = Lookups::load(state, claims.family_id, &fields).await?;
    let input = UpdateRecurringPaymentInput {
        fields,
        is_active: req.is_active,
    };
    let actor = claims.actor();
    let now = state.now();
    let updated = state
        .recurring_repo
        .update(claims.family_id, id, |item| {
            let events = item.update_at(actor, input.clone(), lookups.refs(), now)?;
            Ok((item.clone(), events))
        })
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    RecurringPaymentResponse::try_from_item(&updated.value)
}

/// The request fields shared by `POST` and `PUT`.
struct InputFields<'a> {
    name: String,
    kind: domain::recurring::RecurringKind,
    amount: &'a crate::dto::MoneyInput,
    is_variable_amount: bool,
    frequency: &'a str,
    frequency_config: Option<domain::recurring::RawFrequencyConfig>,
    payment_account_id: AccountId,
    category_id: CategoryId,
    linked_loan_id: Option<LoanId>,
    notes: Option<String>,
}

/// Parses the wire schedule and amount (`RC-06`); name, notes, amount sign and references are
/// validated by the aggregate.
fn build_input(fields: InputFields<'_>) -> Result<RecurringPaymentInput, DomainError> {
    let frequency = PaymentFrequency::parse(fields.frequency)?;
    let schedule = Schedule::try_new(frequency, fields.frequency_config)?;
    let amount = parse_signed_money(fields.amount, "amount")?;
    Ok(RecurringPaymentInput {
        name: fields.name,
        kind: fields.kind,
        amount,
        is_variable_amount: fields.is_variable_amount,
        schedule,
        payment_account_id: fields.payment_account_id,
        category_id: fields.category_id,
        linked_loan_id: fields.linked_loan_id,
        notes: fields.notes,
    })
}

/// What the ports return for the ids in an input (`RecurringRefs`).
struct Lookups {
    account: Option<AccountAccess>,
    category: Option<Category>,
    linked_loan: Option<LinkedLoanView>,
}

impl Lookups {
    async fn load<R, A, C, L, M, P>(
        state: &AppState<R, A, C, L, M, P>,
        family_id: FamilyId,
        input: &RecurringPaymentInput,
    ) -> Result<Self, DomainError>
    where
        A: AccountAccessReader,
        C: CategoryRepository,
        L: LoanLinkReader,
    {
        let account = state
            .account_reader
            .find_account_access(family_id, input.payment_account_id)
            .await?;
        let category = state
            .category_repo
            .find_visible_by_id(family_id, input.category_id)
            .await?;
        let linked_loan = match input.linked_loan_id {
            Some(loan_id) => {
                state
                    .loan_link_reader
                    .linked_loan(family_id, loan_id)
                    .await?
            }
            None => None,
        };
        Ok(Self {
            account,
            category,
            linked_loan,
        })
    }

    fn refs(&self) -> RecurringRefs<'_> {
        RecurringRefs {
            account: self.account.as_ref(),
            category: self.category.as_ref(),
            linked_loan: self.linked_loan.as_ref(),
        }
    }
}
