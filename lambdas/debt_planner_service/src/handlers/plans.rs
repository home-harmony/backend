//! Repayment plan handlers: `POST /loans/repayment-plan/generate` computes and stores a plan
//! (`LN-44`, `LN-45`, `LN-52`, `LN-63..65`); `GET /loans/repayment-plan?strategy=` returns the
//! newest stored plan with `is_stale` (`LN-53`, `LN-54`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::{
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};

use api::{
    auth::AuthClaims,
    errors::{ApiError, ApiJson, domain_error_response},
    response::ok,
};
use domain::{
    debt::{
        DebtError, ExtraBudgetSource, LinkedAccountBalanceReader, LinkedObligationsReader, Loan,
        LoanRepository, LoanStatus, PlanExchangeRate, PlanLoanInput, PortfolioHash,
        PortfolioHashInput, PortfolioLoan, RepaymentPlan, RepaymentPlanCalculator,
        RepaymentPlanInput, RepaymentPlanRepository, Strategy, SurplusReader, SurplusView,
        apply_linked_balances, plan_loan_input_from_loan, portfolio_hash,
    },
    errors::DomainError,
    family::FamilyError,
    fx::FxError,
    ledger::{DatedRate, ExchangeRateReader, FamilyCurrencyReader},
    shared_kernel::{CurrencyCode, FamilyId, LoanId, NonNegativeMoney, YearMonth},
};

use super::parse_non_negative_money;
use crate::{
    app_state::AppState,
    dto::{GenerateRepaymentPlanRequest, MoneyInput, StoredPlanQuery, StoredRepaymentPlanResponse},
};

/// `POST /loans/repayment-plan/generate` — computes one strategy + baseline and stores it
/// (`ViewLoans`; `LN-52`, `LN-63..65`).
pub async fn post_generate_repayment_plan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<GenerateRepaymentPlanRequest>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository
        + LinkedAccountBalanceReader
        + RepaymentPlanRepository
        + Send
        + Sync
        + 'static,
    M: FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: SurplusReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    match generate_plan_workflow(&state, &claims, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn generate_plan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    req: GenerateRepaymentPlanRequest,
) -> Result<StoredRepaymentPlanResponse, DomainError>
where
    L: LoanRepository + LinkedAccountBalanceReader + RepaymentPlanRepository,
    M: FamilyCurrencyReader,
    E: ExchangeRateReader,
    O: LinkedObligationsReader,
    S: SurplusReader,
{
    let home_currency = resolve_home_currency(&*state.membership_reader, claims.family_id).await?;
    let now = state.now();
    // Resolve `extra_budget` before loading loan FX rates so absent/incomplete TDS produces
    // `422 EXTRA_BUDGET_REQUIRED` (`LN-65`), never `EXCHANGE_RATE_UNAVAILABLE`.
    let (extra_budget, extra_budget_source) = resolve_extra_budget(
        &*state.surplus_reader,
        claims.family_id,
        &home_currency,
        req.extra_budget.as_ref(),
        now.date_naive(),
    )
    .await?;

    let mut loans = state
        .loan_repo
        .list_for_family(claims.family_id, true)
        .await?;
    // ADR-0014 revision change 8: plans read a linked loan's derived balance.
    let mut loan_refs: Vec<&mut Loan> = loans.iter_mut().map(|pair| &mut pair.loan).collect();
    apply_linked_balances(&*state.loan_repo, claims.family_id, &mut loan_refs).await?;
    // `LN-45`: today's (UTC) rate from the FX-04 lookup; the response names each rate's date.
    let dated_rates = load_required_rates(
        &*state.rate_reader,
        &home_currency,
        &loans,
        now.date_naive(),
    )
    .await?;
    let rates: BTreeMap<CurrencyCode, Decimal> = dated_rates
        .iter()
        .map(|(quote, found)| (quote.clone(), found.rate))
        .collect();
    // Plan R2 / `LN-60`: one obligations read per request, never one per loan.
    let obligations = state
        .obligations_reader
        .obligations_by_loan(claims.family_id)
        .await?;
    let plan_loans = build_plan_loans(&obligations, &home_currency, &loans, &rates)?;

    let hash = current_portfolio_hash(
        &obligations,
        req.strategy,
        &extra_budget,
        &home_currency,
        &loans,
    )?;
    let mut result = RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
        strategy: req.strategy,
        plan_currency: home_currency,
        start_month: YearMonth::from_utc(now)?,
        extra_budget: extra_budget.clone(),
        loans: plan_loans,
    })?;
    result.exchange_rates = dated_rates
        .into_iter()
        .map(|(quote_currency, found)| PlanExchangeRate {
            quote_currency,
            rate: found.rate,
            rate_date: found.rate_date,
        })
        .collect();
    // `LN-52`: every generation is stored; reads return the newest per strategy.
    let plan = RepaymentPlan::generate_at(
        claims.family_id,
        extra_budget,
        extra_budget_source,
        hash,
        result,
        now,
    )?;
    state.loan_repo.insert_plan(&plan).await?;
    Ok(StoredRepaymentPlanResponse::new(plan, false))
}

async fn resolve_extra_budget<S: SurplusReader>(
    reader: &S,
    family_id: FamilyId,
    home_currency: &CurrencyCode,
    explicit: Option<&MoneyInput>,
    today: NaiveDate,
) -> Result<(NonNegativeMoney, ExtraBudgetSource), DomainError> {
    if let Some(raw) = explicit {
        let money = parse_non_negative_money(raw, "extra_budget")?;
        ensure_currency_match(home_currency, money.currency())?;
        return Ok((money, ExtraBudgetSource::Request));
    }

    let view = reader
        .current_month_surplus(family_id, today)
        .await?
        .ok_or_else(|| {
            DomainError::Debt(DebtError::ExtraBudgetRequired {
                missing_pairs: Vec::new(),
            })
        })?;
    let SurplusView {
        amount,
        source,
        missing_pairs,
    } = view;
    let Some(tds) = amount else {
        return Err(DomainError::Debt(DebtError::ExtraBudgetRequired {
            missing_pairs,
        }));
    };
    ensure_currency_match(home_currency, tds.currency())?;
    let mut clamped = if tds.amount() <= Decimal::ZERO {
        Decimal::ZERO
    } else {
        tds.amount()
    };
    if clamped.scale() < 2 {
        clamped.rescale(2);
    }
    Ok((
        NonNegativeMoney::new(clamped, home_currency.clone())?,
        ExtraBudgetSource::from(source),
    ))
}

/// `GET /loans/repayment-plan?strategy=` — the newest stored plan for `strategy` with
/// `is_stale` (`ViewLoans`; `LN-54`).
pub async fn get_stored_repayment_plan<K, L, M, E, O, S, P>(
    State(state): State<AppState<K, L, M, E, O, S, P>>,
    claims: AuthClaims,
    query: Result<Query<StoredPlanQuery>, QueryRejection>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + RepaymentPlanRepository + Send + Sync + 'static,
    M: FamilyCurrencyReader + Send + Sync + 'static,
    E: Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    S: Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    let strategy = match query {
        Ok(Query(q)) => q.strategy,
        Err(err) => {
            return ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_QUERY_PARAM",
                err.body_text(),
            )
            .into_response();
        }
    };
    match stored_plan_workflow(&state, &claims, strategy).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn stored_plan_workflow<K, L, M, E, O, S, P>(
    state: &AppState<K, L, M, E, O, S, P>,
    claims: &AuthClaims,
    strategy: Strategy,
) -> Result<StoredRepaymentPlanResponse, DomainError>
where
    L: LoanRepository + RepaymentPlanRepository,
    M: FamilyCurrencyReader,
    O: LinkedObligationsReader,
{
    let plan = state
        .loan_repo
        .find_latest_plan(claims.family_id, strategy)
        .await?
        .ok_or(DomainError::Debt(DebtError::PlanNotFound { strategy }))?;
    let home_currency = resolve_home_currency(&*state.membership_reader, claims.family_id).await?;
    let loans = state
        .loan_repo
        .list_for_family(claims.family_id, false)
        .await?;
    let obligations = state
        .obligations_reader
        .obligations_by_loan(claims.family_id)
        .await?;
    let current = current_portfolio_hash(
        &obligations,
        strategy,
        plan.extra_budget(),
        &home_currency,
        &loans,
    )?;
    let is_stale = plan.is_stale(&current);
    Ok(StoredRepaymentPlanResponse::new(plan, is_stale))
}

/// [`portfolio_hash`] of the family's non-deleted `loans` as they are now (`LN-53`). A linked
/// loan contributes no balance, and amounts stay in loan currency, so FX rates play no part.
fn current_portfolio_hash(
    obligations: &HashMap<LoanId, NonNegativeMoney>,
    strategy: Strategy,
    extra_budget: &NonNegativeMoney,
    plan_currency: &CurrencyCode,
    loans: &[domain::debt::LoanWithKind],
) -> Result<PortfolioHash, DomainError> {
    let mut inputs = Vec::with_capacity(loans.len());
    for pair in loans.iter().filter(|pair| !pair.loan.is_deleted()) {
        let loan = &pair.loan;
        let minimum = linked_obligations(obligations, loan).add_positive(loan.monthly_payment())?;
        inputs.push(PortfolioLoan::from_loan(loan, minimum.amount()));
    }
    Ok(portfolio_hash(&PortfolioHashInput {
        strategy,
        extra_budget,
        plan_currency,
        loans: &inputs,
    }))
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

fn ensure_currency_match(
    expected: &CurrencyCode,
    actual: &CurrencyCode,
) -> Result<(), DomainError> {
    if actual != expected {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

/// Looks up every foreign loan currency with the `FX-04` rule for `today` (`LN-45`).
async fn load_required_rates<E: ExchangeRateReader>(
    reader: &E,
    home_currency: &CurrencyCode,
    loans: &[domain::debt::LoanWithKind],
    today: NaiveDate,
) -> Result<BTreeMap<CurrencyCode, DatedRate>, DomainError> {
    let foreign_currencies: BTreeSet<CurrencyCode> = loans
        .iter()
        .filter(|pair| !pair.loan.is_deleted() && pair.loan.status() == LoanStatus::Active)
        .map(|pair| pair.loan.currency())
        .filter(|currency| *currency != home_currency)
        .cloned()
        .collect();

    let mut rates = BTreeMap::new();
    let mut missing_pairs = Vec::new();
    for quote in foreign_currencies {
        match reader.find_rate(home_currency, &quote, today).await? {
            Some(found) if found.rate > Decimal::ZERO => {
                rates.insert(quote, found);
            }
            _ => {
                missing_pairs.push(format!("{quote}/{home_currency}"));
            }
        }
    }

    if !missing_pairs.is_empty() {
        return Err(DomainError::Fx(FxError::ExchangeRateUnavailable {
            missing_pairs,
        }));
    }
    Ok(rates)
}

fn build_plan_loans(
    obligations: &HashMap<LoanId, NonNegativeMoney>,
    home_currency: &CurrencyCode,
    loans: &[domain::debt::LoanWithKind],
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<Vec<PlanLoanInput>, DomainError> {
    loans
        .iter()
        .filter(|pair| !is_debt_free_linked(&pair.loan))
        .map(|pair| build_single_plan_loan(obligations, home_currency, &pair.loan, rates))
        .collect()
}

/// The loan's linked monthly obligations; a loan absent from the map has none (`LN-58`).
fn linked_obligations(
    obligations: &HashMap<LoanId, NonNegativeMoney>,
    loan: &Loan,
) -> NonNegativeMoney {
    obligations
        .get(&loan.id())
        .cloned()
        .unwrap_or_else(|| NonNegativeMoney::zero(loan.currency().clone()))
}

/// An active linked loan whose card carries no debt (derived balance `0`, `LN-25`). It stays
/// `Active` (a linked loan is never paid off), but there is nothing to simulate, and the engine
/// requires a positive balance for every active loan, so it is left out of the plan.
fn is_debt_free_linked(loan: &Loan) -> bool {
    loan.linked_account_id().is_some()
        && !loan.is_deleted()
        && loan.status() == LoanStatus::Active
        && loan.current_balance().is_zero()
}

fn build_single_plan_loan(
    obligations: &HashMap<LoanId, NonNegativeMoney>,
    home_currency: &CurrencyCode,
    loan: &Loan,
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<PlanLoanInput, DomainError> {
    if loan.is_deleted() || loan.status() != LoanStatus::Active {
        return Ok(plan_loan_input_from_loan(
            loan,
            NonNegativeMoney::zero(home_currency.clone()),
        ));
    }

    let debt_service =
        linked_obligations(obligations, loan).add_positive(loan.monthly_payment())?;
    let (balance, minimum, debt_service_cost) = if loan.currency() == home_currency {
        (
            loan.current_balance().clone(),
            loan.monthly_payment().clone().into_non_negative(),
            debt_service.into_non_negative(),
        )
    } else {
        let rate = rates.get(loan.currency()).copied().unwrap_or(Decimal::ONE);
        (
            convert_to_home(loan.current_balance().amount(), rate, home_currency)?,
            convert_to_home(loan.monthly_payment().amount(), rate, home_currency)?,
            convert_to_home(debt_service.amount(), rate, home_currency)?,
        )
    };
    Ok(PlanLoanInput {
        loan_id: loan.id(),
        balance,
        annual_rate_fraction: loan.annual_interest_rate().as_fraction(),
        minimum,
        debt_service_cost: Some(debt_service_cost),
        status: plan_loan_input_from_loan(loan, NonNegativeMoney::zero(home_currency.clone()))
            .status,
    })
}

fn convert_to_home(
    amount: Decimal,
    rate: Decimal,
    home_currency: &CurrencyCode,
) -> Result<NonNegativeMoney, DomainError> {
    let scaled = amount
        .checked_mul(rate)
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "loan FX conversion multiplication",
        })?;
    let mut rounded = scaled.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven);
    if amount > Decimal::ZERO && rounded == Decimal::ZERO {
        rounded = Decimal::new(1, 2);
    }
    NonNegativeMoney::new(rounded, home_currency.clone())
}
