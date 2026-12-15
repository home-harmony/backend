//! Pure payoff simulation engine (`LN-32`..`LN-43`, Slice B7).
//!
//! Dependency rule (enforced by tests): this module imports only `crate::shared_kernel`
//! (ADR-0023 amendment 2026-12-14). It raises its own [`RepaymentError`]; `debt` converts it to
//! the crate error with the same API codes, and wraps [`RepaymentPlanCalculator::run`] /
//! [`monthly_interest`] as `RepaymentPlanCalculator::simulate` / `debt::compute_monthly_interest`.

use std::cmp::{Ordering, Reverse};
use std::collections::BTreeSet;
use std::fmt;

use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::shared_kernel::{CurrencyCode, LoanId, NonNegativeMoney, SignedMoney, YearMonth};

/// Errors of the payoff engine (`S6-P0-4`). Each maps to the crate error with the same API code.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RepaymentError {
    #[error("Cannot mix currencies: expected {expected}, got {actual}")]
    CurrencyMismatch {
        expected: CurrencyCode,
        actual: CurrencyCode,
    },

    #[error("Amount must be strictly positive: {amount}")]
    NonPositiveAmount { amount: Decimal },

    #[error("Amount cannot be negative: {amount}")]
    NegativeAmount { amount: Decimal },

    #[error("Arithmetic overflow during {operation}")]
    ArithmeticOverflow { operation: &'static str },

    #[error("Invalid annual interest rate: {reason}")]
    InvalidInterestRate { reason: String },

    #[error("Invariant violation: {message}")]
    InvariantViolation { message: String },
}

/// Maximum number of months simulated before terminating with unpaid balances (`LN-38`).
pub const MAX_HORIZON_MONTHS: u32 = 600;

const TWELVE: Decimal = Decimal::from_parts(12, 0, 0, false, 0);
const MAX_RATE_FRACTION: Decimal = Decimal::from_parts(9_999_999, 0, 0, false, 6);
const MAX_RATE_SCALE: u32 = 6;
/// Saturates pathological negative-amortization compounding (`10^18`) so high-APR loans
/// (`<= 999.9999%`) over 600 months never overflow `Decimal::MAX` (`~7.9e28`).
const MAX_MONTHLY_INTEREST: Decimal = Decimal::from_parts(0xA764_0000, 0x0DE0_B6B3, 0, false, 0);

/// Target prioritization strategy for allocating the snowflake pool (`LN-34`, `LN-35`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    Avalanche,
    Snowball,
}

/// Lifecycle state of a loan supplied to [`RepaymentPlanCalculator::simulate`] (`LN-40`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanLoanStatus {
    Active,
    Paused,
    PaidOff,
    Deleted,
}

/// One loan input for [`RepaymentPlanCalculator::simulate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanLoanInput {
    pub loan_id: LoanId,
    pub balance: NonNegativeMoney,
    /// Annual interest rate stored as a decimal fraction (`0 ..= 9.999999`, e.g. `0.18` = 18 %).
    pub annual_rate_fraction: Decimal,
    /// Monthly minimum payment applied to the balance (`monthly_payment`), in `plan_currency`.
    pub minimum: NonNegativeMoney,
    /// Monthly cash obligation (`DebtServiceCost = monthly_payment + linked insurance`), in
    /// `plan_currency`, reported on [`LoanPayoffSummary`] and never applied to the balance
    /// (`LN-59`, `LN-61`). Defaults to `minimum` when `None`.
    pub debt_service_cost: Option<NonNegativeMoney>,
    pub status: PlanLoanStatus,
}

/// Full input to [`RepaymentPlanCalculator::simulate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepaymentPlanInput {
    pub strategy: Strategy,
    pub plan_currency: CurrencyCode,
    pub start_month: YearMonth,
    pub extra_budget: NonNegativeMoney,
    pub loans: Vec<PlanLoanInput>,
}

/// Non-active or soft-deleted loan excluded from monthly simulation (`LN-40`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedLoan {
    pub loan_id: LoanId,
    pub status: PlanLoanStatus,
}

/// Per-loan breakdown within a single simulated month (`LN-41`, `LN-42`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanMonthEntry {
    pub loan_id: LoanId,
    pub starting_balance: NonNegativeMoney,
    pub interest: NonNegativeMoney,
    pub principal: SignedMoney,
    pub payment: NonNegativeMoney,
    pub ending_balance: NonNegativeMoney,
}

/// Aggregated portfolio state at the end of a simulated month.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonthlyProjection {
    pub month_index: u32,
    pub year_month: YearMonth,
    pub loans: Vec<LoanMonthEntry>,
    pub total_payment: NonNegativeMoney,
    pub total_interest: NonNegativeMoney,
    pub total_remaining_balance: NonNegativeMoney,
}

/// Per-loan lifetime totals produced by a simulation run (`LN-38`, `LN-39`, `LN-42`, `LN-59`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanPayoffSummary {
    pub loan_id: LoanId,
    pub payoff_month: Option<YearMonth>,
    pub payoff_month_index: Option<u32>,
    pub total_interest: NonNegativeMoney,
    pub total_paid: NonNegativeMoney,
    pub remaining_balance: NonNegativeMoney,
    pub has_negative_amortization: bool,
    /// Monthly cash obligation (`DebtServiceCost`) in `plan_currency`, reported for visibility
    /// and never applied to the loan balance (`LN-59`, `LN-61`).
    pub debt_service_cost: NonNegativeMoney,
}

/// Portfolio summary for either the chosen strategy or the minimum-only baseline (`LN-37`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub months: u32,
    pub total_interest: NonNegativeMoney,
    pub payoff_month: Option<YearMonth>,
}

/// One official rate a plan converted with (`LN-45`): `1 quote_currency = rate plan_currency`,
/// the `FX-04` lookup for the generation date (UTC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanExchangeRate {
    pub quote_currency: CurrencyCode,
    pub rate: Decimal,
    pub rate_date: NaiveDate,
}

/// Complete output of [`RepaymentPlanCalculator::simulate`]. Serializable so a stored plan
/// keeps its whole result (`LN-52`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanResult {
    /// Rates used to convert foreign-currency loans; filled by the caller after simulation,
    /// empty for a single-currency portfolio and for plans stored before Sprint 5 B3.
    #[serde(default)]
    pub exchange_rates: Vec<PlanExchangeRate>,
    pub strategy: Strategy,
    pub plan_currency: CurrencyCode,
    pub summary: PlanSummary,
    pub baseline: PlanSummary,
    pub interest_saved: SignedMoney,
    pub months_saved: i32,
    pub loan_summaries: Vec<LoanPayoffSummary>,
    pub projections: Vec<MonthlyProjection>,
    pub excluded_loans: Vec<ExcludedLoan>,
}

/// Pure, deterministic debt payoff simulator (`LN-32`..`LN-43`).
#[derive(Debug, Clone, Copy, Default)]
pub struct RepaymentPlanCalculator;

#[derive(Debug, Clone)]
struct SimLoanState {
    loan_id: LoanId,
    balance: Decimal,
    rate: Decimal,
    minimum: Decimal,
    debt_service_cost: Decimal,
    total_interest: Decimal,
    total_paid: Decimal,
    payoff_month: Option<YearMonth>,
    payoff_month_index: Option<u32>,
    has_negative_amortization: bool,
}

struct MonthDraft {
    interest: Decimal,
    due: Decimal,
    min_pay: Decimal,
    extra_pay: Decimal,
}

struct SimRun {
    summary: PlanSummary,
    loan_summaries: Vec<LoanPayoffSummary>,
    projections: Vec<MonthlyProjection>,
}

impl Strategy {
    /// Returns the canonical wire representation (`"avalanche"` or `"snowball"`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Avalanche => "avalanche",
            Self::Snowball => "snowball",
        }
    }
}

impl fmt::Display for Strategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl PlanLoanStatus {
    /// Returns the canonical lowercase string representation.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::PaidOff => "paid_off",
            Self::Deleted => "deleted",
        }
    }
}

impl fmt::Display for PlanLoanStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl RepaymentPlanCalculator {
    /// Simulates the requested strategy alongside a minimum-only baseline (`LN-32`..`LN-43`).
    pub fn run(input: &RepaymentPlanInput) -> Result<PlanResult, RepaymentError> {
        ensure_currency(&input.plan_currency, input.extra_budget.currency())?;
        let (mut active, excluded_loans) =
            partition_and_validate_loans(&input.plan_currency, &input.loans)?;
        if active.is_empty() {
            return build_empty_result(input, excluded_loans);
        }

        sort_target_order(&mut active, input.strategy);
        let baseline_states = active.clone();
        let strategy_run = run_simulation(
            active,
            &input.plan_currency,
            input.start_month,
            input.extra_budget.amount(),
            true,
        )?;
        let baseline_run = run_simulation(
            baseline_states,
            &input.plan_currency,
            input.start_month,
            Decimal::ZERO,
            false,
        )?;
        assemble_plan_result(input, strategy_run, baseline_run, excluded_loans)
    }
}

/// Computes exact monthly interest using Banker's rounding (`round_half_even` to 2 dp, `LN-32`).
pub fn monthly_interest(
    balance: Decimal,
    annual_rate_fraction: Decimal,
) -> Result<Decimal, RepaymentError> {
    let annual =
        balance
            .checked_mul(annual_rate_fraction)
            .ok_or(RepaymentError::ArithmeticOverflow {
                operation: "monthly interest multiplication",
            })?;
    let monthly = annual
        .checked_div(TWELVE)
        .ok_or(RepaymentError::ArithmeticOverflow {
            operation: "monthly interest division",
        })?;
    Ok(monthly.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven))
}

fn ensure_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), RepaymentError> {
    if actual != expected {
        return Err(RepaymentError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

fn validate_rate_fraction(fraction: Decimal) -> Result<Decimal, RepaymentError> {
    if fraction < Decimal::ZERO || fraction > MAX_RATE_FRACTION {
        return Err(RepaymentError::InvalidInterestRate {
            reason: format!("interest rate fraction {fraction} must be within 0..=9.999999"),
        });
    }
    let normalized = fraction.normalize();
    if normalized.scale() > MAX_RATE_SCALE {
        return Err(RepaymentError::InvalidInterestRate {
            reason: format!("interest rate fraction {fraction} exceeds {MAX_RATE_SCALE} dp"),
        });
    }
    Ok(normalized)
}

fn partition_and_validate_loans(
    plan_currency: &CurrencyCode,
    loans: &[PlanLoanInput],
) -> Result<(Vec<SimLoanState>, Vec<ExcludedLoan>), RepaymentError> {
    let mut seen_ids = BTreeSet::new();
    let mut active = Vec::new();
    let mut excluded = Vec::new();

    for loan in loans {
        if !seen_ids.insert(loan.loan_id) {
            return Err(RepaymentError::InvariantViolation {
                message: format!(
                    "Duplicate loan_id in repayment plan input: {}",
                    loan.loan_id
                ),
            });
        }
        if loan.status != PlanLoanStatus::Active {
            excluded.push(ExcludedLoan {
                loan_id: loan.loan_id,
                status: loan.status,
            });
            continue;
        }
        active.push(build_active_state(plan_currency, loan)?);
    }

    excluded.sort_by_key(|entry| entry.loan_id);
    Ok((active, excluded))
}

fn build_active_state(
    plan_currency: &CurrencyCode,
    loan: &PlanLoanInput,
) -> Result<SimLoanState, RepaymentError> {
    ensure_currency(plan_currency, loan.balance.currency())?;
    ensure_currency(plan_currency, loan.minimum.currency())?;
    if loan.balance.amount() <= Decimal::ZERO {
        return Err(RepaymentError::NonPositiveAmount {
            amount: loan.balance.amount(),
        });
    }
    let debt_service_cost = match &loan.debt_service_cost {
        Some(dsc) => {
            ensure_currency(plan_currency, dsc.currency())?;
            dsc.amount()
        }
        None => loan.minimum.amount(),
    };
    let rate = validate_rate_fraction(loan.annual_rate_fraction)?;
    Ok(SimLoanState {
        loan_id: loan.loan_id,
        balance: loan.balance.amount(),
        rate,
        minimum: loan.minimum.amount(),
        debt_service_cost,
        total_interest: Decimal::ZERO,
        total_paid: Decimal::ZERO,
        payoff_month: None,
        payoff_month_index: None,
        has_negative_amortization: false,
    })
}

fn sort_target_order(loans: &mut [SimLoanState], strategy: Strategy) {
    loans.sort_by(|a, b| compare_loans(a, b, strategy));
}

fn compare_loans(a: &SimLoanState, b: &SimLoanState, strategy: Strategy) -> Ordering {
    match strategy {
        Strategy::Avalanche => {
            (Reverse(a.rate), a.balance, a.loan_id).cmp(&(Reverse(b.rate), b.balance, b.loan_id))
        }
        Strategy::Snowball => {
            (a.balance, Reverse(a.rate), a.loan_id).cmp(&(b.balance, Reverse(b.rate), b.loan_id))
        }
    }
}

fn run_simulation(
    mut states: Vec<SimLoanState>,
    currency: &CurrencyCode,
    start_month: YearMonth,
    extra_budget: Decimal,
    use_rollover: bool,
) -> Result<SimRun, RepaymentError> {
    let mut projections = Vec::new();
    let mut total_interest = Decimal::ZERO;
    let mut current_ym = start_month;

    for month_index in 1..=MAX_HORIZON_MONTHS {
        if states.iter().all(|s| s.balance == Decimal::ZERO) {
            break;
        }
        let projection = simulate_single_month(
            &mut states,
            currency,
            month_index,
            current_ym,
            extra_budget,
            use_rollover,
        )?;
        total_interest = checked_add(total_interest, projection.total_interest.amount())?;
        projections.push(projection);
        if month_index < MAX_HORIZON_MONTHS && !states.iter().all(|s| s.balance == Decimal::ZERO) {
            current_ym = current_ym
                .next()
                .ok_or(RepaymentError::ArithmeticOverflow {
                    operation: "repayment plan month overflow",
                })?;
        }
    }

    finish_simulation_run(states, currency, projections, total_interest)
}

fn finish_simulation_run(
    states: Vec<SimLoanState>,
    currency: &CurrencyCode,
    projections: Vec<MonthlyProjection>,
    total_interest: Decimal,
) -> Result<SimRun, RepaymentError> {
    // `IMP-15`: a plan in which nothing pays off is still `Ok`; such loans keep
    // `payoff_month == None` and the summary's `payoff_month` stays `None` (`LN-38`).
    let all_paid_off = states.iter().all(|s| s.balance == Decimal::ZERO);
    let payoff_month = all_paid_off
        .then(|| projections.last().map(|p| p.year_month))
        .flatten();
    let months =
        u32::try_from(projections.len()).map_err(|_| RepaymentError::ArithmeticOverflow {
            operation: "projection month count",
        })?;
    let summary = PlanSummary {
        months,
        total_interest: NonNegativeMoney::new(total_interest, currency.clone())?,
        payoff_month,
    };
    let loan_summaries = build_loan_summaries(states, currency)?;
    Ok(SimRun {
        summary,
        loan_summaries,
        projections,
    })
}

fn simulate_single_month(
    states: &mut [SimLoanState],
    currency: &CurrencyCode,
    month_index: u32,
    year_month: YearMonth,
    extra_budget: Decimal,
    use_rollover: bool,
) -> Result<MonthlyProjection, RepaymentError> {
    let (mut drafts, pool) = prepare_minimums(states, extra_budget, use_rollover)?;
    if use_rollover && pool > Decimal::ZERO {
        allocate_snowflake_pool(&mut drafts, pool)?;
    }

    let mut entries = Vec::with_capacity(states.len());
    let mut totals = (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
    for (loan, draft) in states.iter_mut().zip(drafts.iter()) {
        let entry = finalize_loan_month(loan, draft, currency, month_index, year_month)?;
        totals.0 = checked_add(totals.0, entry.payment.amount())?;
        totals.1 = checked_add(totals.1, entry.interest.amount())?;
        totals.2 = checked_add(totals.2, entry.ending_balance.amount())?;
        entries.push(entry);
    }

    Ok(MonthlyProjection {
        month_index,
        year_month,
        loans: entries,
        total_payment: NonNegativeMoney::new(totals.0, currency.clone())?,
        total_interest: NonNegativeMoney::new(totals.1, currency.clone())?,
        total_remaining_balance: NonNegativeMoney::new(totals.2, currency.clone())?,
    })
}

fn prepare_minimums(
    states: &[SimLoanState],
    extra_budget: Decimal,
    use_rollover: bool,
) -> Result<(Vec<MonthDraft>, Decimal), RepaymentError> {
    let mut drafts = Vec::with_capacity(states.len());
    let mut pool = if use_rollover {
        extra_budget
    } else {
        Decimal::ZERO
    };

    for loan in states {
        let (draft, addition) = draft_loan_month(loan, use_rollover)?;
        pool = checked_add(pool, addition)?;
        drafts.push(draft);
    }

    Ok((drafts, pool))
}

fn draft_loan_month(
    loan: &SimLoanState,
    use_rollover: bool,
) -> Result<(MonthDraft, Decimal), RepaymentError> {
    if loan.balance == Decimal::ZERO {
        let addition = if use_rollover {
            loan.minimum
        } else {
            Decimal::ZERO
        };
        let empty = MonthDraft {
            interest: Decimal::ZERO,
            due: Decimal::ZERO,
            min_pay: Decimal::ZERO,
            extra_pay: Decimal::ZERO,
        };
        return Ok((empty, addition));
    }

    let interest = capped_monthly_interest(loan.balance, loan.rate);
    let due = checked_add(loan.balance, interest)?;
    let min_pay = loan.minimum.min(due);
    let addition = if use_rollover {
        checked_sub(loan.minimum, min_pay)?
    } else {
        Decimal::ZERO
    };
    let draft = MonthDraft {
        interest,
        due,
        min_pay,
        extra_pay: Decimal::ZERO,
    };
    Ok((draft, addition))
}

fn allocate_snowflake_pool(
    drafts: &mut [MonthDraft],
    mut pool: Decimal,
) -> Result<(), RepaymentError> {
    for draft in drafts.iter_mut() {
        if pool == Decimal::ZERO {
            break;
        }
        let remaining_due = checked_sub(draft.due, draft.min_pay)?;
        if remaining_due == Decimal::ZERO {
            continue;
        }
        let extra = pool.min(remaining_due);
        draft.extra_pay = extra;
        pool = checked_sub(pool, extra)?;
    }
    Ok(())
}

fn finalize_loan_month(
    loan: &mut SimLoanState,
    draft: &MonthDraft,
    currency: &CurrencyCode,
    month_index: u32,
    year_month: YearMonth,
) -> Result<LoanMonthEntry, RepaymentError> {
    let starting_balance = loan.balance;
    let payment = checked_add(draft.min_pay, draft.extra_pay)?;
    let ending_balance = checked_sub(draft.due, payment)?;
    let principal = checked_sub(payment, draft.interest)?;

    if starting_balance > Decimal::ZERO
        && draft.interest > Decimal::ZERO
        && payment <= draft.interest
    {
        loan.has_negative_amortization = true;
    }
    loan.balance = ending_balance;
    loan.total_interest = checked_add(loan.total_interest, draft.interest)?;
    loan.total_paid = checked_add(loan.total_paid, payment)?;
    if starting_balance > Decimal::ZERO && ending_balance == Decimal::ZERO {
        loan.payoff_month = Some(year_month);
        loan.payoff_month_index = Some(month_index);
    }

    Ok(LoanMonthEntry {
        loan_id: loan.loan_id,
        starting_balance: NonNegativeMoney::new(starting_balance, currency.clone())?,
        interest: NonNegativeMoney::new(draft.interest, currency.clone())?,
        principal: SignedMoney::new(principal, currency.clone()),
        payment: NonNegativeMoney::new(payment, currency.clone())?,
        ending_balance: NonNegativeMoney::new(ending_balance, currency.clone())?,
    })
}

fn build_loan_summaries(
    states: Vec<SimLoanState>,
    currency: &CurrencyCode,
) -> Result<Vec<LoanPayoffSummary>, RepaymentError> {
    let mut indexed: Vec<(usize, SimLoanState)> = states.into_iter().enumerate().collect();
    indexed.sort_by_key(|(idx, s)| (s.payoff_month_index.unwrap_or(u32::MAX), *idx));
    indexed
        .into_iter()
        .map(|(_, s)| {
            Ok(LoanPayoffSummary {
                loan_id: s.loan_id,
                payoff_month: s.payoff_month,
                payoff_month_index: s.payoff_month_index,
                total_interest: NonNegativeMoney::new(s.total_interest, currency.clone())?,
                total_paid: NonNegativeMoney::new(s.total_paid, currency.clone())?,
                remaining_balance: NonNegativeMoney::new(s.balance, currency.clone())?,
                has_negative_amortization: s.has_negative_amortization,
                debt_service_cost: NonNegativeMoney::new(s.debt_service_cost, currency.clone())?,
            })
        })
        .collect()
}

fn assemble_plan_result(
    input: &RepaymentPlanInput,
    strategy_run: SimRun,
    baseline_run: SimRun,
    excluded_loans: Vec<ExcludedLoan>,
) -> Result<PlanResult, RepaymentError> {
    let saved = checked_sub(
        baseline_run.summary.total_interest.amount(),
        strategy_run.summary.total_interest.amount(),
    )?;
    let baseline_months = i32::try_from(baseline_run.summary.months).map_err(|_| {
        RepaymentError::ArithmeticOverflow {
            operation: "baseline month count conversion",
        }
    })?;
    let strategy_months = i32::try_from(strategy_run.summary.months).map_err(|_| {
        RepaymentError::ArithmeticOverflow {
            operation: "strategy month count conversion",
        }
    })?;
    Ok(PlanResult {
        exchange_rates: Vec::new(),
        strategy: input.strategy,
        plan_currency: input.plan_currency.clone(),
        summary: strategy_run.summary,
        baseline: baseline_run.summary,
        interest_saved: SignedMoney::new(saved, input.plan_currency.clone()),
        months_saved: baseline_months - strategy_months,
        loan_summaries: strategy_run.loan_summaries,
        projections: strategy_run.projections,
        excluded_loans,
    })
}

fn build_empty_result(
    input: &RepaymentPlanInput,
    excluded_loans: Vec<ExcludedLoan>,
) -> Result<PlanResult, RepaymentError> {
    let zero_non_neg = NonNegativeMoney::zero(input.plan_currency.clone());
    let summary = PlanSummary {
        months: 0,
        total_interest: zero_non_neg.clone(),
        payoff_month: None,
    };
    Ok(PlanResult {
        exchange_rates: Vec::new(),
        strategy: input.strategy,
        plan_currency: input.plan_currency.clone(),
        summary: summary.clone(),
        baseline: summary,
        interest_saved: SignedMoney::zero(input.plan_currency.clone()),
        months_saved: 0,
        loan_summaries: Vec::new(),
        projections: Vec::new(),
        excluded_loans,
    })
}

fn capped_monthly_interest(balance: Decimal, annual_rate_fraction: Decimal) -> Decimal {
    match monthly_interest(balance, annual_rate_fraction) {
        Ok(interest) => interest.min(MAX_MONTHLY_INTEREST),
        Err(_) => MAX_MONTHLY_INTEREST,
    }
}

fn checked_add(a: Decimal, b: Decimal) -> Result<Decimal, RepaymentError> {
    a.checked_add(b).ok_or(RepaymentError::ArithmeticOverflow {
        operation: "repayment plan addition",
    })
}

fn checked_sub(a: Decimal, b: Decimal) -> Result<Decimal, RepaymentError> {
    a.checked_sub(b).ok_or(RepaymentError::ArithmeticOverflow {
        operation: "repayment plan subtraction",
    })
}

#[cfg(test)]
#[test]
fn max_monthly_interest_matches_10_pow_18() {
    assert_eq!(
        MAX_MONTHLY_INTEREST,
        Decimal::from(1_000_000_000_000_000_000_i64)
    );
}
