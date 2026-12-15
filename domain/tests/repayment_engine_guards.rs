//! Payoff engine guards that the `LN-32`..`LN-43` specs leave implicit: input rejection,
//! the all-excluded result, wire labels and interest-overflow saturation.
//!
//! The spec-backed behaviour tests live in `ln_loan_repayment.rs`. These use only the public
//! `domain::debt` API, because `debt::repayment` may not contain `super::` paths
//! (`module_boundaries.rs`, ADR-0023).

use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use domain::{
    debt::{
        DebtError, PlanLoanInput, PlanLoanStatus, RepaymentPlanCalculator, RepaymentPlanInput,
        Strategy, compute_monthly_interest,
    },
    errors::DomainError,
    shared_kernel::{CurrencyCode, LoanId, NonNegativeMoney, YearMonth},
};

type TestResult = Result<(), DomainError>;

#[test]
fn strategy_labels_match_wire_format() {
    for (strategy, label) in [
        (Strategy::Avalanche, "avalanche"),
        (Strategy::Snowball, "snowball"),
    ] {
        assert_eq!(strategy.as_str(), label);
        assert_eq!(strategy.to_string(), label);
    }
}

#[test]
fn plan_loan_status_labels_match_wire_format() {
    for (status, label) in [
        (PlanLoanStatus::Active, "active"),
        (PlanLoanStatus::Paused, "paused"),
        (PlanLoanStatus::PaidOff, "paid_off"),
        (PlanLoanStatus::Deleted, "deleted"),
    ] {
        assert_eq!(status.as_str(), label);
        assert_eq!(status.to_string(), label);
    }
}

#[test]
fn all_loans_excluded_returns_empty_zero_plan() -> TestResult {
    let paused = LoanId::new_v4();
    let deleted = LoanId::new_v4();
    let mut loans = vec![
        loan(paused, dec!(500.00), dec!(0.10), dec!(50.00))?,
        loan(deleted, dec!(800.00), dec!(0.05), dec!(40.00))?,
    ];
    loans[0].status = PlanLoanStatus::Paused;
    loans[1].status = PlanLoanStatus::Deleted;

    let result = RepaymentPlanCalculator::simulate(&input(Strategy::Snowball, loans)?)?;

    assert_eq!(result.strategy, Strategy::Snowball);
    assert_eq!(result.summary.months, 0);
    assert_eq!(result.summary.payoff_month, None);
    assert_eq!(result.summary.total_interest.amount(), Decimal::ZERO);
    assert_eq!(result.baseline, result.summary);
    assert_eq!(result.interest_saved.amount(), Decimal::ZERO);
    assert_eq!(result.months_saved, 0);
    assert!(result.loan_summaries.is_empty());
    assert!(result.projections.is_empty());
    let mut expected = vec![
        (paused, PlanLoanStatus::Paused),
        (deleted, PlanLoanStatus::Deleted),
    ];
    expected.sort_by_key(|(id, _)| *id);
    let excluded: Vec<_> = result
        .excluded_loans
        .iter()
        .map(|e| (e.loan_id, e.status))
        .collect();
    assert_eq!(excluded, expected);
    Ok(())
}

#[test]
fn rejects_extra_budget_in_another_currency() -> TestResult {
    let mut plan = input(Strategy::Avalanche, vec![sample_loan()?])?;
    plan.extra_budget = NonNegativeMoney::new(dec!(10.00), usd()?)?;

    let err = RepaymentPlanCalculator::simulate(&plan).err();

    assert!(matches!(err, Some(DomainError::CurrencyMismatch { .. })));
    Ok(())
}

#[test]
fn rejects_loan_balance_or_minimum_in_another_currency() -> TestResult {
    let mut balance_usd = sample_loan()?;
    balance_usd.balance = NonNegativeMoney::new(dec!(100.00), usd()?)?;
    let mut minimum_usd = sample_loan()?;
    minimum_usd.minimum = NonNegativeMoney::new(dec!(10.00), usd()?)?;

    for bad in [balance_usd, minimum_usd] {
        let err = RepaymentPlanCalculator::simulate(&input(Strategy::Avalanche, vec![bad])?).err();
        assert!(matches!(err, Some(DomainError::CurrencyMismatch { .. })));
    }
    Ok(())
}

#[test]
fn rejects_active_loan_with_zero_balance() -> TestResult {
    let zero = loan(LoanId::new_v4(), Decimal::ZERO, dec!(0.10), dec!(10.00))?;

    let err = RepaymentPlanCalculator::simulate(&input(Strategy::Avalanche, vec![zero])?).err();

    assert!(matches!(err, Some(DomainError::NonPositiveAmount { .. })));
    Ok(())
}

#[test]
fn rejects_rate_outside_range_or_beyond_six_decimals() -> TestResult {
    for rate in [dec!(-0.01), dec!(10.0), dec!(0.1234567)] {
        let bad = loan(LoanId::new_v4(), dec!(100.00), rate, dec!(10.00))?;
        let err = RepaymentPlanCalculator::simulate(&input(Strategy::Avalanche, vec![bad])?).err();
        assert!(
            matches!(
                err,
                Some(DomainError::Debt(DebtError::InvalidInterestRate { .. }))
            ),
            "rate {rate} must be rejected, got {err:?}"
        );
    }
    Ok(())
}

#[test]
fn accepts_maximum_rate_written_with_trailing_zeros() -> TestResult {
    let max_rate = loan(
        LoanId::new_v4(),
        dec!(100.00),
        dec!(9.99999900),
        dec!(200.00),
    )?;

    let result = RepaymentPlanCalculator::simulate(&input(Strategy::Avalanche, vec![max_rate])?)?;

    assert_eq!(result.summary.months, 1);
    Ok(())
}

#[test]
fn rejects_duplicate_loan_ids() -> TestResult {
    let id = LoanId::new_v4();
    let loans = vec![
        loan(id, dec!(100.00), dec!(0.10), dec!(10.00))?,
        loan(id, dec!(200.00), dec!(0.10), dec!(10.00))?,
    ];

    let err = RepaymentPlanCalculator::simulate(&input(Strategy::Avalanche, loans)?).err();

    assert!(matches!(err, Some(DomainError::InvariantViolation { .. })));
    Ok(())
}

#[test]
fn compute_monthly_interest_reports_multiplication_overflow() {
    let err = compute_monthly_interest(Decimal::MAX, dec!(9.999999)).err();

    assert!(matches!(
        err,
        Some(DomainError::ArithmeticOverflow {
            operation: "monthly interest multiplication"
        })
    ));
}

/// The interest overflow is saturated to `10^18` instead of being reported, so the run fails
/// only later, when `balance + interest` itself overflows.
#[test]
fn interest_overflow_saturates_and_fails_on_balance_addition() -> TestResult {
    let huge = loan(LoanId::new_v4(), Decimal::MAX, dec!(9.999999), dec!(10.00))?;

    let err = RepaymentPlanCalculator::simulate(&input(Strategy::Avalanche, vec![huge])?).err();

    assert!(matches!(
        err,
        Some(DomainError::ArithmeticOverflow {
            operation: "repayment plan addition"
        })
    ));
    Ok(())
}

fn eur() -> Result<CurrencyCode, DomainError> {
    CurrencyCode::try_from("EUR")
}

fn usd() -> Result<CurrencyCode, DomainError> {
    CurrencyCode::try_from("USD")
}

fn loan(
    loan_id: LoanId,
    balance: Decimal,
    annual_rate_fraction: Decimal,
    minimum: Decimal,
) -> Result<PlanLoanInput, DomainError> {
    Ok(PlanLoanInput {
        loan_id,
        balance: NonNegativeMoney::new(balance, eur()?)?,
        annual_rate_fraction,
        minimum: NonNegativeMoney::new(minimum, eur()?)?,
        debt_service_cost: None,
        status: PlanLoanStatus::Active,
    })
}

fn sample_loan() -> Result<PlanLoanInput, DomainError> {
    loan(LoanId::new_v4(), dec!(100.00), dec!(0.10), dec!(10.00))
}

fn input(strategy: Strategy, loans: Vec<PlanLoanInput>) -> Result<RepaymentPlanInput, DomainError> {
    Ok(RepaymentPlanInput {
        strategy,
        plan_currency: eur()?,
        start_month: YearMonth::from_ym(2026, 12)?,
        extra_budget: NonNegativeMoney::zero(eur()?),
        loans,
    })
}
