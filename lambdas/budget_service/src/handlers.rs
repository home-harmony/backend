//! HTTP handlers for Monthly Budget (`/budget/{year}/{month}*`, `BG-01..39`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use chrono::NaiveDate;
use rust_decimal::Decimal;

use api::{
    auth::AuthClaims,
    errors::{ApiJson, domain_error_response},
    response::{created, ok},
};
use domain::{
    budget::{
        BudgetEnvelope, BudgetError, BudgetEvaluationInput, BudgetLoanCommitment, BudgetLoanReader,
        BudgetRepository, CreateDraftOutcome, EnvelopeInput, MonthlyBudget, MonthlySpendingEntry,
        MonthlySpendingReader, SeedDraftInput, SpendingEntryKind, evaluate_budget, seed_draft,
    },
    debt::LinkedObligationsReader,
    errors::DomainError,
    events::DomainEvent,
    family::FamilyError,
    ledger::{Category, CategoryRepository, ExchangeRateReader, FamilyCurrencyReader},
    recurring::{
        PaymentFrequency, RecurringListFilter, RecurringPayment, RecurringPaymentRepository,
    },
    shared_kernel::{CategoryId, CurrencyCode, EventPublisher, FamilyId, YearMonth},
};

use crate::{
    app_state::AppState,
    dto::{BudgetResponse, PutBudgetEnvelopesRequest, parse_signed_money},
};

/// `POST /budget/{year}/{month}` — idempotently seeds a draft budget (`ManageBudget`; `BG-01..06`,
/// `BG-33..35`). Returns `201 Created` on creation or `200 OK` if the month already has a budget.
#[allow(clippy::type_complexity)]
pub async fn post_create_draft<B, R, C, E, M, P, S, L, O>(
    State(state): State<AppState<B, R, C, E, M, P, S, L, O>>,
    claims: AuthClaims,
    Path((raw_year, raw_month)): Path<(String, String)>,
) -> Response
where
    B: BudgetRepository + 'static,
    R: RecurringPaymentRepository + 'static,
    C: CategoryRepository + 'static,
    E: ExchangeRateReader + 'static,
    M: FamilyCurrencyReader + Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
    S: MonthlySpendingReader + 'static,
    L: BudgetLoanReader + 'static,
    O: LinkedObligationsReader + 'static,
{
    let ym = match parse_year_month_path(&raw_year, &raw_month) {
        Ok(ym) => ym,
        Err(err) => return domain_error_response(err),
    };
    match create_draft_workflow(&state, &claims, ym).await {
        Ok((resp, true)) => created(resp).into_response(),
        Ok((resp, false)) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `GET /budget/{year}/{month}` — returns the month's budget (`ViewBudget`; `BG-07..15`,
/// `BG-29`, `BG-36`, `BG-39`).
#[allow(clippy::type_complexity)]
pub async fn get_budget<B, R, C, E, M, P, S, L, O>(
    State(state): State<AppState<B, R, C, E, M, P, S, L, O>>,
    claims: AuthClaims,
    Path((raw_year, raw_month)): Path<(String, String)>,
) -> Response
where
    B: BudgetRepository + 'static,
    R: RecurringPaymentRepository + 'static,
    C: CategoryRepository + 'static,
    E: ExchangeRateReader + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
    S: MonthlySpendingReader + 'static,
    L: BudgetLoanReader + 'static,
    O: LinkedObligationsReader + 'static,
{
    let ym = match parse_year_month_path(&raw_year, &raw_month) {
        Ok(ym) => ym,
        Err(err) => return domain_error_response(err),
    };
    match get_budget_workflow(&state, &claims, ym).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `PUT /budget/{year}/{month}/envelopes` — replaces expected income and all envelopes of a draft
/// (`ManageBudget`; `BG-16..25`, `BG-32`, `BG-37..39`).
#[allow(clippy::type_complexity)]
pub async fn put_envelopes<B, R, C, E, M, P, S, L, O>(
    State(state): State<AppState<B, R, C, E, M, P, S, L, O>>,
    claims: AuthClaims,
    Path((raw_year, raw_month)): Path<(String, String)>,
    ApiJson(req): ApiJson<PutBudgetEnvelopesRequest>,
) -> Response
where
    B: BudgetRepository + 'static,
    R: RecurringPaymentRepository + 'static,
    C: CategoryRepository + 'static,
    E: ExchangeRateReader + 'static,
    M: Send + Sync + 'static,
    P: Send + Sync + 'static,
    S: MonthlySpendingReader + 'static,
    L: BudgetLoanReader + 'static,
    O: LinkedObligationsReader + 'static,
{
    let ym = match parse_year_month_path(&raw_year, &raw_month) {
        Ok(ym) => ym,
        Err(err) => return domain_error_response(err),
    };
    match put_envelopes_workflow(&state, &claims, ym, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

/// `POST /budget/{year}/{month}/approve` — transitions a draft to active and emits
/// `BudgetApproved` (`ManageBudget`; `BG-25..28`).
#[allow(clippy::type_complexity)]
pub async fn post_approve<B, R, C, E, M, P, S, L, O>(
    State(state): State<AppState<B, R, C, E, M, P, S, L, O>>,
    claims: AuthClaims,
    Path((raw_year, raw_month)): Path<(String, String)>,
) -> Response
where
    B: BudgetRepository + 'static,
    R: RecurringPaymentRepository + 'static,
    C: CategoryRepository + 'static,
    E: ExchangeRateReader + 'static,
    M: Send + Sync + 'static,
    P: EventPublisher + Send + Sync + 'static,
    S: MonthlySpendingReader + 'static,
    L: BudgetLoanReader + 'static,
    O: LinkedObligationsReader + 'static,
{
    let ym = match parse_year_month_path(&raw_year, &raw_month) {
        Ok(ym) => ym,
        Err(err) => return domain_error_response(err),
    };
    match approve_workflow(&state, &claims, ym).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn create_draft_workflow<B, R, C, E, M, P, S, L, O>(
    state: &AppState<B, R, C, E, M, P, S, L, O>,
    claims: &AuthClaims,
    ym: YearMonth,
) -> Result<(BudgetResponse, bool), DomainError>
where
    B: BudgetRepository,
    R: RecurringPaymentRepository,
    C: CategoryRepository,
    E: ExchangeRateReader,
    M: FamilyCurrencyReader,
    P: EventPublisher,
    S: MonthlySpendingReader,
    L: BudgetLoanReader,
    O: LinkedObligationsReader,
{
    let category_names = load_category_names(&*state.category_repo, claims.family_id).await?;
    if let Some(existing) = state
        .budget_repo
        .find_by_month(claims.family_id, ym)
        .await?
    {
        let resp = build_evaluated_response(state, &existing, &category_names).await?;
        return Ok((resp, false));
    }

    let home_currency = resolve_home_currency(&*state.membership_reader, claims.family_id).await?;
    let recurring = load_active_recurring(&*state.recurring_repo, claims.family_id).await?;
    let now = state.now();
    let rates = load_seeding_rates(
        &*state.rate_reader,
        &home_currency,
        &recurring,
        now.date_naive(),
    )
    .await?;
    let previous = match ym.previous() {
        Some(prev_ym) => {
            state
                .budget_repo
                .find_by_month(claims.family_id, prev_ym)
                .await?
        }
        None => None,
    };

    let (draft, events) = seed_draft(&SeedDraftInput {
        family_id: claims.family_id,
        actor: claims.actor(),
        year_month: ym,
        home_currency: &home_currency,
        recurring_payments: &recurring,
        category_names: &category_names,
        rates: &rates,
        previous_budget: previous.as_ref(),
        now,
    })?;

    match state.budget_repo.create_if_absent(&draft).await? {
        CreateDraftOutcome::Created(budget) => {
            publish_best_effort(&*state.publisher, &events).await;
            let resp = build_evaluated_response(state, &budget, &category_names).await?;
            Ok((resp, true))
        }
        CreateDraftOutcome::Existing(budget) => {
            let resp = build_evaluated_response(state, &budget, &category_names).await?;
            Ok((resp, false))
        }
    }
}

async fn get_budget_workflow<B, R, C, E, M, P, S, L, O>(
    state: &AppState<B, R, C, E, M, P, S, L, O>,
    claims: &AuthClaims,
    ym: YearMonth,
) -> Result<BudgetResponse, DomainError>
where
    B: BudgetRepository,
    R: RecurringPaymentRepository,
    C: CategoryRepository,
    E: ExchangeRateReader,
    S: MonthlySpendingReader,
    L: BudgetLoanReader,
    O: LinkedObligationsReader,
{
    let budget = state
        .budget_repo
        .find_by_month(claims.family_id, ym)
        .await?
        .ok_or(BudgetError::BudgetNotFound { year_month: ym })?;
    let category_names = load_category_names(&*state.category_repo, claims.family_id).await?;
    build_evaluated_response(state, &budget, &category_names).await
}

async fn put_envelopes_workflow<B, R, C, E, M, P, S, L, O>(
    state: &AppState<B, R, C, E, M, P, S, L, O>,
    claims: &AuthClaims,
    ym: YearMonth,
    req: PutBudgetEnvelopesRequest,
) -> Result<BudgetResponse, DomainError>
where
    B: BudgetRepository,
    R: RecurringPaymentRepository,
    C: CategoryRepository,
    E: ExchangeRateReader,
    S: MonthlySpendingReader,
    L: BudgetLoanReader,
    O: LinkedObligationsReader,
{
    let total_income = parse_signed_money(&req.total_income_expected, "total_income_expected")?;
    let inputs = parse_envelope_inputs(&req)?;
    let categories = load_categories_map(&*state.category_repo, claims.family_id).await?;
    let category_names = categories_to_names(&categories);
    let actor = claims.actor();

    let updated = state
        .budget_repo
        .update_budget(claims.family_id, ym, |budget| {
            budget.replace_envelopes(actor, total_income.clone(), inputs.clone(), &categories)?;
            Ok(Vec::new())
        })
        .await?;
    build_evaluated_response(state, &updated.value, &category_names).await
}

async fn approve_workflow<B, R, C, E, M, P, S, L, O>(
    state: &AppState<B, R, C, E, M, P, S, L, O>,
    claims: &AuthClaims,
    ym: YearMonth,
) -> Result<BudgetResponse, DomainError>
where
    B: BudgetRepository,
    R: RecurringPaymentRepository,
    C: CategoryRepository,
    E: ExchangeRateReader,
    P: EventPublisher,
    S: MonthlySpendingReader,
    L: BudgetLoanReader,
    O: LinkedObligationsReader,
{
    let actor = claims.actor();
    let now = state.now();
    let updated = state
        .budget_repo
        .update_budget(claims.family_id, ym, |budget| budget.approve_at(actor, now))
        .await?;
    publish_best_effort(&*state.publisher, &updated.events).await;
    let category_names = load_category_names(&*state.category_repo, claims.family_id).await?;
    build_evaluated_response(state, &updated.value, &category_names).await
}

async fn build_evaluated_response<B, R, C, E, M, P, S, L, O>(
    state: &AppState<B, R, C, E, M, P, S, L, O>,
    budget: &MonthlyBudget,
    category_names: &HashMap<CategoryId, String>,
) -> Result<BudgetResponse, DomainError>
where
    R: RecurringPaymentRepository,
    E: ExchangeRateReader,
    S: MonthlySpendingReader,
    L: BudgetLoanReader,
    O: LinkedObligationsReader,
{
    let family_id = budget.family_id();
    let recurring = load_active_recurring(&*state.recurring_repo, family_id).await?;
    let loans = state.loan_reader.list_loans_for_budget(family_id).await?;
    let linked_obligations = state
        .obligations_reader
        .obligations_by_loan(family_id)
        .await?;
    let spending_entries = state
        .spending_reader
        .list_monthly_spending(family_id, budget.year_month())
        .await?;

    let read_day = state.now().date_naive();
    let (read_day_rates, dated_rates) = load_evaluation_rates(
        &*state.rate_reader,
        budget,
        &recurring,
        &loans,
        &spending_entries,
        read_day,
    )
    .await?;

    let eval = evaluate_budget(&BudgetEvaluationInput {
        budget,
        category_names,
        recurring_payments: &recurring,
        loans: &loans,
        linked_obligations: &linked_obligations,
        spending_entries: &spending_entries,
        read_day_rates: &read_day_rates,
        dated_rates: &dated_rates,
    })?;
    Ok(BudgetResponse::from_evaluation(budget, eval))
}

async fn load_active_recurring<R: RecurringPaymentRepository>(
    repo: &R,
    family_id: FamilyId,
) -> Result<Vec<RecurringPayment>, DomainError> {
    repo.list_for_family(
        family_id,
        RecurringListFilter {
            include_inactive: false,
            linked_loan_id: None,
        },
    )
    .await
}

type EvaluationRates = (
    BTreeMap<CurrencyCode, Decimal>,
    BTreeMap<(CurrencyCode, NaiveDate), Decimal>,
);

async fn load_evaluation_rates<E: ExchangeRateReader>(
    reader: &E,
    budget: &MonthlyBudget,
    recurring: &[RecurringPayment],
    loans: &[BudgetLoanCommitment],
    entries: &[MonthlySpendingEntry],
    read_day: NaiveDate,
) -> Result<EvaluationRates, DomainError> {
    let home = budget.currency();
    let read_currencies = collect_read_day_currencies(home, recurring, loans);
    let dated_keys = collect_entry_rate_keys(home, budget.envelopes(), entries);

    let mut queries: BTreeSet<(CurrencyCode, NaiveDate)> = dated_keys;
    for currency in &read_currencies {
        queries.insert((currency.clone(), read_day));
    }

    let mut dated_rates = BTreeMap::new();
    for (quote, date) in queries {
        if let Some(found) = reader.find_rate(home, &quote, date).await?
            && found.rate > Decimal::ZERO
        {
            dated_rates.insert((quote, date), found.rate);
        }
    }

    let read_day_rates = read_currencies
        .into_iter()
        .filter_map(|quote| {
            dated_rates
                .get(&(quote.clone(), read_day))
                .copied()
                .map(|rate| (quote, rate))
        })
        .collect();
    Ok((read_day_rates, dated_rates))
}

fn collect_read_day_currencies(
    home: &CurrencyCode,
    recurring: &[RecurringPayment],
    loans: &[BudgetLoanCommitment],
) -> BTreeSet<CurrencyCode> {
    let mut set = BTreeSet::new();
    for item in recurring {
        if item.is_active()
            && !item.is_deleted()
            && item.linked_loan_id().is_none()
            && item.schedule().frequency() != PaymentFrequency::Irregular
            && item.amount().currency() != home
        {
            set.insert(item.amount().currency().clone());
        }
    }
    for loan in loans {
        if !loan.is_deleted && loan.monthly_payment.currency() != home {
            set.insert(loan.monthly_payment.currency().clone());
        }
    }
    set
}

fn collect_entry_rate_keys(
    home: &CurrencyCode,
    envelopes: &[BudgetEnvelope],
    entries: &[MonthlySpendingEntry],
) -> BTreeSet<(CurrencyCode, NaiveDate)> {
    let env_cats: HashSet<CategoryId> = envelopes.iter().map(BudgetEnvelope::category_id).collect();
    entries
        .iter()
        .filter(|entry| match entry.kind {
            SpendingEntryKind::LoanPayment => true,
            SpendingEntryKind::Expense => {
                entry.category_id.is_some_and(|cid| env_cats.contains(&cid))
            }
        })
        .filter(|entry| entry.amount.currency() != home)
        .map(|entry| (entry.amount.currency().clone(), entry.occurred_date))
        .collect()
}

/// Parses `{year}/{month}` path parameters (`BG-05`): padded or unpadded month (`1..=12`), year
/// `1970..=9999`, anything else → `422 INVALID_YEAR_MONTH`.
pub fn parse_year_month_path(raw_year: &str, raw_month: &str) -> Result<YearMonth, DomainError> {
    let invalid = || DomainError::InvalidYearMonth {
        reason: format!("invalid year/month path '{raw_year}/{raw_month}'"),
    };
    if raw_year.is_empty()
        || !raw_year.bytes().all(|b| b.is_ascii_digit())
        || !(1..=2).contains(&raw_month.len())
        || !raw_month.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let year: i32 = raw_year.parse().map_err(|_| invalid())?;
    let month: u32 = raw_month.parse().map_err(|_| invalid())?;
    YearMonth::from_ym(year, month)
}

fn parse_envelope_inputs(
    req: &PutBudgetEnvelopesRequest,
) -> Result<Vec<EnvelopeInput>, DomainError> {
    req.envelopes
        .iter()
        .map(|env| {
            Ok(EnvelopeInput {
                kind: env.kind,
                category_id: env.category_id,
                limit_amount: parse_signed_money(&env.limit_amount, "limit_amount")?,
                order_index: env.order_index,
                alert_threshold_percent: env.alert_threshold_percent,
            })
        })
        .collect()
}

async fn resolve_home_currency<M: FamilyCurrencyReader>(
    reader: &M,
    family_id: FamilyId,
) -> Result<CurrencyCode, DomainError> {
    reader
        .find_home_currency(family_id)
        .await?
        .ok_or(DomainError::Family(FamilyError::FamilyNotFound {
            family_id,
        }))
}

async fn load_categories_map<C: CategoryRepository>(
    repo: &C,
    family_id: FamilyId,
) -> Result<HashMap<CategoryId, Category>, DomainError> {
    // Include soft-deleted so `replace_envelopes` distinguishes `410 CATEGORY_DELETED` (`BG-32`)
    // from `404 CATEGORY_NOT_FOUND` (`BG-18`).
    let rows = repo.list_for_family(family_id, None, true).await?;
    Ok(rows.into_iter().map(|cat| (cat.id(), cat)).collect())
}

async fn load_category_names<C: CategoryRepository>(
    repo: &C,
    family_id: FamilyId,
) -> Result<HashMap<CategoryId, String>, DomainError> {
    let rows = repo.list_for_family(family_id, None, true).await?;
    Ok(rows
        .into_iter()
        .map(|cat| (cat.id(), cat.name().as_ref().to_owned()))
        .collect())
}

fn categories_to_names(categories: &HashMap<CategoryId, Category>) -> HashMap<CategoryId, String> {
    categories
        .iter()
        .map(|(id, cat)| (*id, cat.name().as_ref().to_owned()))
        .collect()
}

async fn load_seeding_rates<E: ExchangeRateReader>(
    reader: &E,
    home_currency: &CurrencyCode,
    items: &[RecurringPayment],
    seeding_day: NaiveDate,
) -> Result<BTreeMap<CurrencyCode, Decimal>, DomainError> {
    let foreign: BTreeSet<CurrencyCode> = items
        .iter()
        .filter(|item| {
            item.is_active()
                && !item.is_deleted()
                && item.schedule().frequency() != PaymentFrequency::Irregular
        })
        .map(|item| item.amount().currency())
        .filter(|currency| *currency != home_currency)
        .cloned()
        .collect();

    let mut rates = BTreeMap::new();
    for quote in foreign {
        if let Some(found) = reader.find_rate(home_currency, &quote, seeding_day).await?
            && found.rate > Decimal::ZERO
        {
            rates.insert(quote, found.rate);
        }
    }
    Ok(rates)
}

async fn publish_best_effort<P: EventPublisher>(publisher: &P, events: &[DomainEvent]) {
    if events.is_empty() {
        return;
    }
    if let Err(err) = publisher.publish(events).await {
        tracing::error!(error = %err, count = events.len(), "Best-effort EventBridge publish failed");
    }
}
