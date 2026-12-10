//! Compute-only repayment plan generation handler (`POST /loans/repayment-plan/generate`, `LN-44`, `LN-45`).

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    extract::State,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use rust_decimal::{Decimal, RoundingStrategy};

use api::{
    auth::AuthClaims,
    errors::{ApiJson, domain_error_response},
    response::ok,
};
use domain::{
    debt::{
        LinkedAccountBalanceReader, LinkedObligationsReader, Loan, LoanRepository, LoanStatus,
        PlanLoanInput, RepaymentPlanCalculator, RepaymentPlanInput, apply_linked_balances,
        plan_loan_input_from_loan,
    },
    errors::DomainError,
    ledger::{ExchangeRateReader, FamilyCurrencyReader},
    shared_kernel::{CurrencyCode, FamilyId, NonNegativeMoney, YearMonth},
};

use super::parse_non_negative_money;
use crate::{
    app_state::AppState,
    dto::{GenerateRepaymentPlanRequest, RepaymentPlanResponse},
};

/// `POST /loans/repayment-plan/generate` — computes one strategy + baseline on demand (`ViewLoans`).
pub async fn post_generate_repayment_plan<K, L, M, E, O, P>(
    State(state): State<AppState<K, L, M, E, O, P>>,
    claims: AuthClaims,
    ApiJson(req): ApiJson<GenerateRepaymentPlanRequest>,
) -> Response
where
    K: Send + Sync + 'static,
    L: LoanRepository + LinkedAccountBalanceReader + Send + Sync + 'static,
    M: FamilyCurrencyReader + Send + Sync + 'static,
    E: ExchangeRateReader + Send + Sync + 'static,
    O: LinkedObligationsReader + Send + Sync + 'static,
    P: Send + Sync + 'static,
{
    match generate_plan_workflow(&state, &claims, req).await {
        Ok(resp) => ok(resp).into_response(),
        Err(err) => domain_error_response(err),
    }
}

async fn generate_plan_workflow<K, L, M, E, O, P>(
    state: &AppState<K, L, M, E, O, P>,
    claims: &AuthClaims,
    req: GenerateRepaymentPlanRequest,
) -> Result<RepaymentPlanResponse, DomainError>
where
    L: LoanRepository + LinkedAccountBalanceReader,
    M: FamilyCurrencyReader,
    E: ExchangeRateReader,
    O: LinkedObligationsReader,
{
    let extra_budget = parse_non_negative_money(&req.extra_budget, "extra_budget")?;
    let home_currency = resolve_home_currency(&*state.membership_reader, claims.family_id).await?;
    ensure_currency_match(&home_currency, extra_budget.currency())?;

    let mut loans = state
        .loan_repo
        .list_for_family(claims.family_id, true)
        .await?;
    // ADR-0014 revision change 8: plans read a linked loan's derived balance.
    let mut loan_refs: Vec<&mut Loan> = loans.iter_mut().map(|pair| &mut pair.loan).collect();
    apply_linked_balances(&*state.loan_repo, claims.family_id, &mut loan_refs).await?;
    let rates = load_required_rates(&*state.rate_reader, &home_currency, &loans).await?;
    let plan_loans = build_plan_loans(
        &*state.obligations_reader,
        claims.family_id,
        &home_currency,
        &loans,
        &rates,
    )
    .await?;

    let result = RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
        strategy: req.strategy,
        plan_currency: home_currency,
        start_month: YearMonth::from_utc(Utc::now())?,
        extra_budget,
        loans: plan_loans,
    })?;
    Ok(RepaymentPlanResponse::from(result))
}

async fn resolve_home_currency<M: FamilyCurrencyReader>(
    reader: &M,
    family_id: FamilyId,
) -> Result<CurrencyCode, DomainError> {
    reader
        .find_home_currency(family_id)
        .await?
        .ok_or(DomainError::FamilyNotFound { family_id })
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

async fn load_required_rates<E: ExchangeRateReader>(
    reader: &E,
    home_currency: &CurrencyCode,
    loans: &[domain::debt::LoanWithKind],
) -> Result<BTreeMap<CurrencyCode, Decimal>, DomainError> {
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
        match reader.find_latest_rate(home_currency, &quote).await? {
            Some(rate) if rate > Decimal::ZERO => {
                rates.insert(quote, rate);
            }
            _ => {
                missing_pairs.push(format!("{quote}/{home_currency}"));
            }
        }
    }

    if !missing_pairs.is_empty() {
        return Err(DomainError::ExchangeRateUnavailable { missing_pairs });
    }
    Ok(rates)
}

async fn build_plan_loans<O: LinkedObligationsReader>(
    obligations_reader: &O,
    family_id: domain::shared_kernel::FamilyId,
    home_currency: &CurrencyCode,
    loans: &[domain::debt::LoanWithKind],
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<Vec<PlanLoanInput>, DomainError> {
    let mut out = Vec::with_capacity(loans.len());
    for pair in loans {
        let input = build_single_plan_loan(
            obligations_reader,
            family_id,
            home_currency,
            &pair.loan,
            rates,
        )
        .await?;
        out.push(input);
    }
    Ok(out)
}

async fn build_single_plan_loan<O: LinkedObligationsReader>(
    obligations_reader: &O,
    family_id: domain::shared_kernel::FamilyId,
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

    let linked = obligations_reader
        .sum_monthly_obligations(family_id, loan.id(), loan.currency())
        .await?;
    let debt_service = linked.add_positive(loan.monthly_payment())?;
    let (balance, minimum) = if loan.currency() == home_currency {
        (
            loan.current_balance().clone(),
            debt_service.into_non_negative(),
        )
    } else {
        let rate = rates.get(loan.currency()).copied().unwrap_or(Decimal::ONE);
        (
            convert_to_home(loan.current_balance().amount(), rate, home_currency)?,
            convert_to_home(debt_service.amount(), rate, home_currency)?,
        )
    };
    Ok(PlanLoanInput {
        loan_id: loan.id(),
        balance,
        annual_rate_fraction: loan.annual_interest_rate().as_fraction(),
        minimum,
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
